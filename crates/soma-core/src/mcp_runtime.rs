use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axon_ops_adapter::{LoadedToolSchema, ToolDirectoryEntry, reject_legacy_ops_api};
use axon_protocol::{ToolAccessMode, ToolSchema, validate_tool_identifier};
use parking_lot::RwLock;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    ActiveMcpExtensionSpec, ExtensionMcpServerV1, McpExtensionRuntimeSnapshot, McpRuntimeStatus,
    SHELL_METACHARS, SOMA_CORE_VERSION, ToolSourceDescriptor,
};

/// Default per-request timeout for MCP stdio JSON-RPC calls (15 seconds).
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 15_000;

/// Default timeout for the MCP stdio `initialize` handshake (10 seconds).
pub const DEFAULT_MCP_INIT_TIMEOUT_MS: u64 = 10_000;

/// MCP protocol revisions accepted during `initialize` version negotiation.
pub const SUPPORTED_MCP_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26"];

const MIN_MCP_TIMEOUT_MS: u64 = 100;
const MAX_MCP_TIMEOUT_MS: u64 = 120_000;
const MAX_RPC_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Crash restart backoff and circuit-breaker policy for MCP stdio extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRestartPolicy {
    pub max_restarts: u32,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub reset_window_ms: u64,
}

impl Default for McpRestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 3,
            base_backoff_ms: 500,
            max_backoff_ms: 30_000,
            reset_window_ms: 60_000,
        }
    }
}

/// Snapshot of crash count, backoff delay, and circuit-breaker state for one MCP extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRestartStatus {
    pub extension_id: String,
    pub crash_count: u32,
    pub max_restarts: u32,
    pub backoff_ms: u64,
    pub next_retry_after_ms: u64,
    pub exhausted: bool,
    pub last_diagnostic: Option<String>,
}

const BUILTIN_TOOL_NAMES: &[&str] = &[
    "list_files",
    "read_file",
    "list_symbols",
    "search_text",
    "glob_files",
    "git_status",
    "git_diff",
    "edit_file",
    "multi_replace",
    "write_file",
    "run_command",
    "load_skill",
    "web_fetch",
    "start_background_command",
    "background_command_status",
    "stop_background_command",
    "context_recall",
    "compact_context",
    "todo_write",
    "ask_user",
    "lsp_diagnostics",
    "lsp_definition",
    "lsp_references",
    "enter_plan_mode",
    "submit_plan",
    "delegate_subagent",
    "subagent_status",
];

const SENSITIVE_ENV_PREFIXES: &[&str] = &[
    "AXON_",
    "SOMA_INTERNAL_",
    "AWS_SECRET_",
    "AWS_SESSION_",
    "LD_",
    "DYLD_",
];

const SENSITIVE_ENV_EXACT: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "SSH_AUTH_SOCK",
    "NODE_OPTIONS",
];

const SENSITIVE_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_PRIVATE_KEY",
    "_ACCESS_KEY",
];

#[cfg(windows)]
const BASELINE_ENV_KEYS: &[&str] = &["PATH", "SYSTEMROOT", "COMSPEC", "TEMP", "TMP", "PATHEXT"];

#[cfg(not(windows))]
const BASELINE_ENV_KEYS: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG"];

/// Structured result of invoking one external MCP tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallOutput {
    pub ok: bool,
    pub output_text: String,
    pub error: Option<String>,
    pub duration_ms: u64,
}

/// Errors produced when dispatching a tool call to an out-of-process MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpCallError {
    NotFound(String),
    Degraded {
        extension_id: String,
        diagnostic: String,
    },
}

#[derive(Debug)]
enum McpProcError {
    Timeout(u64),
    Exited(String),
    InvalidJsonRpc(String),
    RpcError(String),
    Io(String),
}

impl McpProcError {
    fn diagnostic(&self) -> String {
        match self {
            Self::Timeout(ms) => format!("MCP request timed out after {ms}ms; process tree killed"),
            Self::Exited(stderr) if !stderr.is_empty() => {
                format!("MCP process exited unexpectedly: {stderr}")
            }
            Self::Exited(_) => "MCP process exited unexpectedly".to_string(),
            Self::InvalidJsonRpc(msg) => format!("invalid MCP JSON-RPC frame: {msg}"),
            Self::RpcError(msg) => format!("MCP RPC error: {msg}"),
            Self::Io(msg) => format!("MCP I/O error: {msg}"),
        }
    }
}

struct McpServerProcess {
    pid: u32,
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
    fn spawn(ext_dir: &Path, server: &ExtensionMcpServerV1) -> Result<Self, McpProcError> {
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

    fn send_notification(&mut self, method: &str, params: Value) -> Result<(), McpProcError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(&msg)
    }

    fn send_request(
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

    fn poll_exited(&mut self) -> Option<String> {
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

    fn terminate(&mut self) {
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

#[derive(Debug, Clone)]
pub(crate) struct RegisteredMcpTool {
    pub extension_id: String,
    pub server_name: String,
    pub remote_tool_name: String,
    pub loaded: LoadedToolSchema,
    pub entry: ToolDirectoryEntry,
}

impl RegisteredMcpTool {
    pub(crate) fn source_descriptor(&self) -> ToolSourceDescriptor {
        ToolSourceDescriptor {
            tool_name: self.entry.name.clone(),
            source_kind: "mcp_extension".to_string(),
            extension_id: Some(self.extension_id.clone()),
            server_name: Some(self.server_name.clone()),
            remote_tool_name: Some(self.remote_tool_name.clone()),
        }
    }
}

#[derive(Debug)]
struct RunningMcpExtension {
    scope_id: Uuid,
    servers: BTreeMap<String, Arc<Mutex<McpServerProcess>>>,
    http_servers: BTreeMap<String, Arc<crate::mcp_http::McpHttpClient>>,
    tools: Vec<RegisteredMcpTool>,
}

#[derive(Debug, Clone)]
struct ExtensionRestartRecord {
    crash_count: u32,
    last_crash_at: Option<Instant>,
    last_diagnostic: Option<String>,
}

impl ExtensionRestartRecord {
    fn backoff_ms(&self, policy: &McpRestartPolicy) -> u64 {
        if self.crash_count == 0 {
            return 0;
        }
        let shift = (self.crash_count - 1).min(10);
        policy
            .base_backoff_ms
            .saturating_mul(1u64 << shift)
            .min(policy.max_backoff_ms)
    }

    fn to_status(&self, ext_id: &str, policy: &McpRestartPolicy) -> McpRestartStatus {
        let backoff_ms = self.backoff_ms(policy);
        let exhausted = self.crash_count >= policy.max_restarts;
        let next_retry_after_ms = match self.last_crash_at {
            Some(ts) => {
                let elapsed = ts.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                backoff_ms.saturating_sub(elapsed)
            }
            None => 0,
        };
        McpRestartStatus {
            extension_id: ext_id.to_string(),
            crash_count: self.crash_count,
            max_restarts: policy.max_restarts,
            backoff_ms,
            next_retry_after_ms,
            exhausted,
            last_diagnostic: self.last_diagnostic.clone(),
        }
    }
}

#[derive(Debug, Default)]
struct McpRuntimeState {
    extensions: BTreeMap<String, RunningMcpExtension>,
    tools: BTreeMap<String, RegisteredMcpTool>,
    restart_policy: McpRestartPolicy,
    restart_states: BTreeMap<String, ExtensionRestartRecord>,
    last_specs: BTreeMap<String, ActiveMcpExtensionSpec>,
}

/// Out-of-process manager for `mcp.stdio.v1` extension servers bound to `ExtensionScope`.
#[derive(Debug, Default)]
pub struct McpRuntime {
    state: RwLock<McpRuntimeState>,
}

impl Drop for McpRuntime {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

impl McpRuntime {
    /// Creates an empty [`McpRuntime`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty [`McpRuntime`] with an explicit crash restart backoff policy.
    #[must_use]
    pub fn with_restart_policy(policy: McpRestartPolicy) -> Self {
        Self {
            state: RwLock::new(McpRuntimeState {
                restart_policy: policy,
                ..McpRuntimeState::default()
            }),
        }
    }

    /// Updates the crash restart backoff and circuit-breaker policy.
    pub fn set_restart_policy(&self, policy: McpRestartPolicy) {
        self.state.write().restart_policy = policy;
    }

    /// Returns the current crash/backoff status for `ext_id`, if any crash has been recorded.
    #[must_use]
    pub fn restart_status(&self, ext_id: &str) -> Option<McpRestartStatus> {
        let state = self.state.read();
        let rec = state.restart_states.get(ext_id)?;
        Some(rec.to_status(ext_id, &state.restart_policy))
    }

    /// Resets crash count and backoff state for `ext_id`.
    pub fn reset_restart_backoff(&self, ext_id: &str) {
        self.state.write().restart_states.remove(ext_id);
    }

    /// Returns `Ok(())` if `ext_id` is eligible for automatic restart right now, or an error
    /// explaining the remaining backoff window or open circuit breaker.
    pub fn can_restart_now(&self, ext_id: &str) -> Result<(), String> {
        let state = self.state.read();
        let Some(rec) = state.restart_states.get(ext_id) else {
            return Ok(());
        };
        if let Some(last) = rec.last_crash_at
            && last.elapsed() >= Duration::from_millis(state.restart_policy.reset_window_ms)
        {
            return Ok(());
        }
        let status = rec.to_status(ext_id, &state.restart_policy);
        if status.exhausted {
            let last = status
                .last_diagnostic
                .as_deref()
                .unwrap_or("unknown failure");
            return Err(format!(
                "MCP extension '{ext_id}' restart circuit breaker open ({}/{} crashes; last: {last})",
                status.crash_count, status.max_restarts
            ));
        }
        if status.next_retry_after_ms > 0 {
            return Err(format!(
                "MCP extension '{ext_id}' is in restart backoff for {}ms (crash {}/{})",
                status.next_retry_after_ms, status.crash_count, status.max_restarts
            ));
        }
        Ok(())
    }

    /// Starts and registers a single MCP extension directly (recording its spec for restarts).
    pub fn start_extension(
        &self,
        ext_id: &str,
        scope_id: Uuid,
        source_dir: &Path,
        servers: Vec<ExtensionMcpServerV1>,
        http_servers: Vec<crate::McpHttpConfig>,
    ) -> Result<(), String> {
        let spec = ActiveMcpExtensionSpec {
            extension_id: ext_id.to_string(),
            scope_id,
            source_dir: source_dir.to_path_buf(),
            servers,
            http_servers,
        };
        let previous = {
            let mut state = self.state.write();
            state
                .last_specs
                .insert(spec.extension_id.clone(), spec.clone());
            if let Some(old) = state.extensions.remove(ext_id) {
                for tool in &old.tools {
                    state.tools.remove(&tool.entry.name);
                }
                Some(old)
            } else {
                None
            }
        };
        if let Some(old) = previous {
            terminate_extension_servers(old);
        }

        match start_extension_servers(&spec) {
            Ok(running) => {
                let mut state = self.state.write();
                let conflict = running.tools.iter().find_map(|tool| {
                    state
                        .tools
                        .contains_key(&tool.entry.name)
                        .then(|| tool.entry.name.clone())
                });
                if let Some(conflict_name) = conflict {
                    drop(state);
                    terminate_extension_servers(running);
                    let diag = format!("MCP tool name conflict: '{conflict_name}'");
                    self.record_crash(ext_id, &diag);
                    return Err(diag);
                }
                for tool in &running.tools {
                    state.tools.insert(tool.entry.name.clone(), tool.clone());
                }
                state.extensions.insert(ext_id.to_string(), running);
                state.restart_states.remove(ext_id);
                Ok(())
            }
            Err(diag) => {
                self.record_crash(ext_id, &diag);
                Err(diag)
            }
        }
    }

    /// Attempts to restart a crashed or stopped extension using its last known spec while
    /// enforcing exponential backoff and the circuit-breaker crash ceiling.
    pub fn try_restart_extension(&self, ext_id: &str) -> Result<McpRestartStatus, String> {
        self.can_restart_now(ext_id)?;
        let spec = {
            let state = self.state.read();
            state
                .last_specs
                .get(ext_id)
                .cloned()
                .ok_or_else(|| format!("no recorded MCP spec for extension '{ext_id}'"))?
        };
        let mut refreshed = spec;
        refreshed.scope_id = Uuid::new_v4();

        match start_extension_servers(&refreshed) {
            Ok(running) => {
                let mut state = self.state.write();
                let conflict = running.tools.iter().find_map(|tool| {
                    state
                        .tools
                        .contains_key(&tool.entry.name)
                        .then(|| tool.entry.name.clone())
                });
                if let Some(conflict_name) = conflict {
                    drop(state);
                    terminate_extension_servers(running);
                    let diag = format!("MCP tool name conflict: '{conflict_name}'");
                    self.record_crash(ext_id, &diag);
                    return Err(diag);
                }
                for tool in &running.tools {
                    state.tools.insert(tool.entry.name.clone(), tool.clone());
                }
                state.last_specs.insert(ext_id.to_string(), refreshed);
                state.extensions.insert(ext_id.to_string(), running);
                state.restart_states.remove(ext_id);
                Ok(McpRestartStatus {
                    extension_id: ext_id.to_string(),
                    crash_count: 0,
                    max_restarts: state.restart_policy.max_restarts,
                    backoff_ms: 0,
                    next_retry_after_ms: 0,
                    exhausted: false,
                    last_diagnostic: None,
                })
            }
            Err(diag) => {
                let status = self.record_crash(ext_id, &diag);
                Err(format!(
                    "MCP extension '{ext_id}' restart failed (crash {}/{}, backoff {}ms): {diag}",
                    status.crash_count, status.max_restarts, status.backoff_ms
                ))
            }
        }
    }

    /// Scans live stdio subprocesses, reaps any that have exited unexpectedly (preventing zombies),
    /// removes their owning extensions' registered tools, and records crash backoff counters.
    ///
    /// Returns `(extension_id, server_name, pid)` tuples for each reaped dead process.
    pub fn reap_dead_processes(&self) -> Vec<(String, String, u32)> {
        let mut reaped = Vec::new();
        let mut dead_exts: Vec<(String, String)> = Vec::new();
        let mut removed_exts = Vec::new();

        {
            let mut state = self.state.write();
            for (ext_id, running) in &state.extensions {
                for (srv_name, proc_arc) in &running.servers {
                    let mut proc = proc_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(exit_diag) = proc.poll_exited() {
                        let pid = proc.pid;
                        reaped.push((ext_id.clone(), srv_name.clone(), pid));
                        dead_exts.push((
                            ext_id.clone(),
                            format!(
                                "server '{srv_name}' (pid {pid}) exited unexpectedly: {exit_diag}"
                            ),
                        ));
                    }
                }
            }

            let mut seen_dead = HashSet::new();
            for (ext_id, diag) in dead_exts {
                if seen_dead.insert(ext_id.clone())
                    && let Some(ext) = state.extensions.remove(&ext_id)
                {
                    for tool in &ext.tools {
                        state.tools.remove(&tool.entry.name);
                    }
                    removed_exts.push(ext);
                    record_crash_locked(&mut state, &ext_id, &diag);
                }
            }
        }

        for ext in removed_exts {
            terminate_extension_servers(ext);
        }

        reaped
    }

    fn record_crash(&self, ext_id: &str, diagnostic: &str) -> McpRestartStatus {
        let mut state = self.state.write();
        record_crash_locked(&mut state, ext_id, diagnostic)
    }

    /// Reconciles live MCP subprocesses against the desired set of active extensions.
    ///
    /// Returns `(extension_id, diagnostic)` pairs for extensions that failed startup/handshake
    /// and were isolated and torn down atomically.
    pub(crate) fn reconcile(&self, desired: &[ActiveMcpExtensionSpec]) -> Vec<(String, String)> {
        let desired_map: BTreeMap<&str, &ActiveMcpExtensionSpec> = desired
            .iter()
            .map(|spec| (spec.extension_id.as_str(), spec))
            .collect();

        // Phase 1: remove extensions no longer desired or whose scope_id changed.
        let mut removed_exts = Vec::new();
        let mut to_start = Vec::new();
        let mut existing_tool_names = HashSet::new();
        {
            let mut state = self.state.write();
            let stale_ids: Vec<String> = state
                .extensions
                .iter()
                .filter_map(|(id, running)| match desired_map.get(id.as_str()) {
                    Some(spec) if spec.scope_id == running.scope_id => None,
                    _ => Some(id.clone()),
                })
                .collect();

            for id in stale_ids {
                if let Some(ext) = state.extensions.remove(&id) {
                    for tool in &ext.tools {
                        state.tools.remove(&tool.entry.name);
                    }
                    removed_exts.push(ext);
                }
                if !desired_map.contains_key(id.as_str()) {
                    state.last_specs.remove(&id);
                }
            }

            for tool_name in state.tools.keys() {
                existing_tool_names.insert(tool_name.clone());
            }

            for spec in desired {
                state
                    .last_specs
                    .insert(spec.extension_id.clone(), spec.clone());
                if !state.extensions.contains_key(&spec.extension_id) {
                    to_start.push(spec.clone());
                }
            }
        }

        // Terminate removed subprocess trees outside any outer lock.
        for ext in removed_exts {
            terminate_extension_servers(ext);
        }

        // Phase 2: start newly active extensions outside the runtime lock.
        let mut failures = Vec::new();
        for spec in to_start {
            match start_extension_servers(&spec) {
                Ok(running) => {
                    let mut state = self.state.write();
                    let conflict = running.tools.iter().find_map(|tool| {
                        let name = &tool.entry.name;
                        if state.tools.contains_key(name) || existing_tool_names.contains(name) {
                            Some(name.clone())
                        } else {
                            None
                        }
                    });
                    if let Some(conflict_name) = conflict {
                        drop(state);
                        terminate_extension_servers(running);
                        let diag = format!("MCP tool name conflict: '{conflict_name}'");
                        self.record_crash(&spec.extension_id, &diag);
                        failures.push((spec.extension_id, diag));
                    } else {
                        for tool in &running.tools {
                            existing_tool_names.insert(tool.entry.name.clone());
                            state.tools.insert(tool.entry.name.clone(), tool.clone());
                        }
                        state.extensions.insert(spec.extension_id.clone(), running);
                        state.restart_states.remove(&spec.extension_id);
                    }
                }
                Err(diag) => {
                    self.record_crash(&spec.extension_id, &diag);
                    failures.push((spec.extension_id, diag));
                }
            }
        }

        failures
    }

    /// Calls an external MCP tool by namespaced name (`ext.<ext_id>.<server>.<tool>`).
    ///
    /// Transport errors, timeouts, crashes, or invalid JSON-RPC frames immediately terminate
    /// the owning extension's process tree and remove all of its registered tools.
    pub fn call_tool(
        &self,
        namespaced_tool: &str,
        arguments: &Value,
        timeout_override_ms: Option<u64>,
    ) -> Result<McpCallOutput, McpCallError> {
        let (ext_id, remote_tool_name, proc_arc) = {
            let state = self.state.read();
            let tool = state
                .tools
                .get(namespaced_tool)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            let ext = state
                .extensions
                .get(&tool.extension_id)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            let proc_arc = ext
                .servers
                .get(&tool.server_name)
                .cloned()
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            (
                tool.extension_id.clone(),
                tool.remote_tool_name.clone(),
                proc_arc,
            )
        };

        let started = Instant::now();
        let rpc_res = {
            let mut proc = proc_arc.lock().unwrap_or_else(|e| e.into_inner());
            proc.send_request(
                "tools/call",
                json!({
                    "name": remote_tool_name,
                    "arguments": arguments,
                }),
                timeout_override_ms,
            )
        };
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        match rpc_res {
            Ok(result) => {
                let is_error = result
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let raw_text = extract_mcp_result_text(&result);
                let redacted = redact_mcp_output(&raw_text);
                Ok(McpCallOutput {
                    ok: !is_error,
                    output_text: redacted.clone(),
                    error: is_error.then_some(redacted),
                    duration_ms,
                })
            }
            Err(McpProcError::RpcError(msg)) => {
                let redacted = redact_mcp_output(&msg);
                Ok(McpCallOutput {
                    ok: false,
                    output_text: String::new(),
                    error: Some(redacted),
                    duration_ms,
                })
            }
            Err(fatal) => {
                let diagnostic = fatal.diagnostic();
                self.shutdown_extension(&ext_id);
                self.record_crash(&ext_id, &diagnostic);
                Err(McpCallError::Degraded {
                    extension_id: ext_id,
                    diagnostic,
                })
            }
        }
    }

    /// Async tool dispatcher handling both `mcp.stdio.v1` and `mcp.http.v1` extension tools.
    pub async fn call_tool_async(
        &self,
        namespaced_tool: &str,
        arguments: &Value,
        timeout_override_ms: Option<u64>,
    ) -> Result<McpCallOutput, McpCallError> {
        let http_target = {
            let state = self.state.read();
            let tool = state
                .tools
                .get(namespaced_tool)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            let ext = state
                .extensions
                .get(&tool.extension_id)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            ext.http_servers
                .get(&tool.server_name)
                .cloned()
                .map(|c| (tool.extension_id.clone(), tool.remote_tool_name.clone(), c))
        };
        if let Some((ext_id, remote_tool_name, client)) = http_target {
            match client.call_tool(&remote_tool_name, arguments.clone()).await {
                Ok(mut out) => {
                    out.output_text = redact_mcp_output(&out.output_text);
                    out.error = out.error.map(|e| redact_mcp_output(&e));
                    return Ok(out);
                }
                Err(McpCallError::Degraded { diagnostic, .. }) => {
                    self.shutdown_extension(&ext_id);
                    return Err(McpCallError::Degraded {
                        extension_id: ext_id,
                        diagnostic,
                    });
                }
                Err(err) => return Err(err),
            }
        }
        self.call_tool(namespaced_tool, arguments, timeout_override_ms)
    }

    /// Terminates and removes all MCP subprocesses and tools owned by `ext_id`.
    pub fn shutdown_extension(&self, ext_id: &str) {
        let removed = {
            let mut state = self.state.write();
            let Some(ext) = state.extensions.remove(ext_id) else {
                return;
            };
            for tool in &ext.tools {
                state.tools.remove(&tool.entry.name);
            }
            ext
        };
        terminate_extension_servers(removed);
    }

    /// Terminates every running MCP subprocess across all extensions.
    pub fn shutdown_all(&self) {
        let removed: Vec<RunningMcpExtension> = {
            let mut state = self.state.write();
            state.tools.clear();
            state.last_specs.clear();
            std::mem::take(&mut state.extensions)
                .into_values()
                .collect()
        };
        for ext in removed {
            terminate_extension_servers(ext);
        }
    }

    /// Returns active OS PIDs owned by `ext_id` (useful for lifecycle/teardown verification).
    #[must_use]
    pub fn extension_pids(&self, ext_id: &str) -> Vec<u32> {
        let state = self.state.read();
        let Some(ext) = state.extensions.get(ext_id) else {
            return Vec::new();
        };
        ext.servers
            .values()
            .map(|srv| srv.lock().unwrap_or_else(|e| e.into_inner()).pid)
            .collect()
    }

    pub(crate) fn runtime_snapshots(&self) -> BTreeMap<String, McpExtensionRuntimeSnapshot> {
        let state = self.state.read();
        state
            .extensions
            .iter()
            .map(|(ext_id, ext)| {
                let mut tools: Vec<String> =
                    ext.tools.iter().map(|t| t.entry.name.clone()).collect();
                tools.sort();
                (
                    ext_id.clone(),
                    McpExtensionRuntimeSnapshot {
                        status: McpRuntimeStatus::Running,
                        tools,
                        diagnostic: None,
                    },
                )
            })
            .collect()
    }

    pub(crate) fn lookup_tool(&self, namespaced_tool: &str) -> Option<RegisteredMcpTool> {
        self.state.read().tools.get(namespaced_tool).cloned()
    }

    pub(crate) fn all_schemas(&self) -> Vec<ToolSchema> {
        self.state
            .read()
            .tools
            .values()
            .map(|t| t.loaded.schema.clone())
            .collect()
    }

    pub(crate) fn list_directory(&self) -> Vec<ToolDirectoryEntry> {
        self.state
            .read()
            .tools
            .values()
            .map(|t| t.entry.clone())
            .collect()
    }

    pub(crate) fn tool_sources(&self) -> Vec<ToolSourceDescriptor> {
        self.state
            .read()
            .tools
            .values()
            .map(RegisteredMcpTool::source_descriptor)
            .collect()
    }

    pub(crate) fn load_schema(&self, name: &str) -> Option<LoadedToolSchema> {
        self.state.read().tools.get(name).map(|t| t.loaded.clone())
    }
}

fn start_extension_servers(spec: &ActiveMcpExtensionSpec) -> Result<RunningMcpExtension, String> {
    let mut servers = BTreeMap::new();
    let mut tools = Vec::new();
    let mut local_names = HashSet::new();

    for server in &spec.servers {
        let mut proc = match McpServerProcess::spawn(&spec.source_dir, server) {
            Ok(p) => p,
            Err(err) => {
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' start failed: {}",
                    server.name,
                    err.diagnostic()
                ));
            }
        };

        let init_timeout_ms = server
            .timeout_ms
            .unwrap_or(DEFAULT_MCP_INIT_TIMEOUT_MS)
            .clamp(MIN_MCP_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS);
        let init_res = proc.send_request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "axon-soma",
                    "version": SOMA_CORE_VERSION,
                }
            }),
            Some(init_timeout_ms),
        );
        let init_payload = match init_res {
            Ok(val) => val,
            Err(McpProcError::Timeout(ms)) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' initialization timed out after {ms}ms; process tree killed",
                    server.name
                ));
            }
            Err(err) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' initialize failed: {}",
                    server.name,
                    err.diagnostic()
                ));
            }
        };

        let negotiated_version = init_payload
            .get("protocolVersion")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if negotiated_version.is_empty()
            || !SUPPORTED_MCP_PROTOCOL_VERSIONS.contains(&negotiated_version)
        {
            let received = if negotiated_version.is_empty() {
                "<missing>"
            } else {
                negotiated_version
            };
            proc.terminate();
            terminate_server_map(&servers);
            return Err(format!(
                "server '{}' protocol version negotiation failed: received '{received}' (client requested '{MCP_PROTOCOL_VERSION}', supported: {})",
                server.name,
                SUPPORTED_MCP_PROTOCOL_VERSIONS.join(", ")
            ));
        }

        if let Err(err) = proc.send_notification("notifications/initialized", json!({})) {
            proc.terminate();
            terminate_server_map(&servers);
            return Err(format!(
                "server '{}' initialized notification failed: {}",
                server.name,
                err.diagnostic()
            ));
        }

        let list_res = proc.send_request("tools/list", json!({}), None);
        let listed = match list_res {
            Ok(val) => val,
            Err(err) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' tools/list failed: {}",
                    server.name,
                    err.diagnostic()
                ));
            }
        };

        let discovered = match parse_discovered_tools(&spec.extension_id, server, &listed) {
            Ok(items) => items,
            Err(diag) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' tool discovery failed: {diag}",
                    server.name
                ));
            }
        };

        for item in discovered {
            if !local_names.insert(item.entry.name.clone()) {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "duplicate MCP tool name '{}' declared by extension '{}'",
                    item.entry.name, spec.extension_id
                ));
            }
            tools.push(item);
        }

        servers.insert(server.name.clone(), Arc::new(Mutex::new(proc)));
    }

    let mut http_servers = BTreeMap::new();
    for http_cfg in &spec.http_servers {
        let client = match crate::mcp_http::McpHttpClient::new(http_cfg.clone()) {
            Ok(c) => Arc::new(c),
            Err(err) => {
                terminate_server_map(&servers);
                return Err(format!(
                    "HTTP MCP server '{}' config failed: {err}",
                    http_cfg.name
                ));
            }
        };
        let init_client = Arc::clone(&client);
        let init_res = std::thread::spawn(move || -> Result<Vec<ToolSchema>, String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| format!("build runtime failed: {err}"))?;
            rt.block_on(async move {
                init_client
                    .initialize()
                    .await
                    .map_err(|err| err.to_string())?;
                init_client
                    .list_tools()
                    .await
                    .map_err(|err| err.to_string())
            })
        })
        .join()
        .map_err(|_| format!("HTTP MCP server '{}' init thread panicked", http_cfg.name));

        let listed_tools = match init_res {
            Ok(Ok(items)) => items,
            Ok(Err(err)) | Err(err) => {
                terminate_server_map(&servers);
                return Err(format!(
                    "HTTP MCP server '{}' initialize/list_tools failed: {err}",
                    http_cfg.name
                ));
            }
        };

        for raw_schema in listed_tools {
            let namespaced = format!(
                "ext.{}.{}.{}",
                spec.extension_id, http_cfg.name, raw_schema.name
            );
            if BUILTIN_TOOL_NAMES.contains(&namespaced.as_str()) {
                terminate_server_map(&servers);
                return Err(format!(
                    "HTTP MCP tool '{namespaced}' collides with built-in tool"
                ));
            }
            if let Err(err) = validate_tool_identifier(&namespaced) {
                terminate_server_map(&servers);
                return Err(err.to_string());
            }
            if let Err(err) = reject_legacy_ops_api(&namespaced) {
                terminate_server_map(&servers);
                return Err(err.to_string());
            }
            let access_mode =
                if http_cfg.read_only_hint && raw_schema.access_mode == ToolAccessMode::ReadOnly {
                    ToolAccessMode::ReadOnly
                } else {
                    raw_schema.access_mode
                };
            let schema = ToolSchema {
                name: namespaced.clone(),
                description: raw_schema.description.clone(),
                access_mode,
                input_schema: raw_schema.input_schema.clone(),
                idempotent: access_mode == ToolAccessMode::ReadOnly,
            };
            let loaded = match LoadedToolSchema::from_schema(schema) {
                Ok(l) => l,
                Err(err) => {
                    terminate_server_map(&servers);
                    return Err(err.to_string());
                }
            };
            let entry = ToolDirectoryEntry {
                name: namespaced.clone(),
                summary: if raw_schema.description.is_empty() {
                    format!(
                        "HTTP MCP tool {} from {}/{}",
                        raw_schema.name, spec.extension_id, http_cfg.name
                    )
                } else {
                    raw_schema.description
                },
                access_mode,
                tags: vec![
                    "mcp".to_string(),
                    "mcp_http".to_string(),
                    format!("ext:{}", spec.extension_id),
                    format!("server:{}", http_cfg.name),
                ],
            };
            if !local_names.insert(namespaced.clone()) {
                terminate_server_map(&servers);
                return Err(format!(
                    "duplicate MCP tool name '{namespaced}' declared by extension '{}'",
                    spec.extension_id
                ));
            }
            tools.push(RegisteredMcpTool {
                extension_id: spec.extension_id.clone(),
                server_name: http_cfg.name.clone(),
                remote_tool_name: raw_schema.name,
                loaded,
                entry,
            });
        }
        http_servers.insert(http_cfg.name.clone(), client);
    }

    Ok(RunningMcpExtension {
        scope_id: spec.scope_id,
        servers,
        http_servers,
        tools,
    })
}

fn parse_discovered_tools(
    ext_id: &str,
    server: &ExtensionMcpServerV1,
    result: &Value,
) -> Result<Vec<RegisteredMcpTool>, String> {
    let Some(arr) = result.get("tools").and_then(Value::as_array) else {
        return Err("tools/list response missing 'tools' array".to_string());
    };

    let mut out = Vec::with_capacity(arr.len());
    for raw_tool in arr {
        let Some(raw_name) = raw_tool.get("name").and_then(Value::as_str) else {
            return Err("tool entry missing string 'name'".to_string());
        };
        if raw_name.is_empty()
            || raw_name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("invalid MCP tool name '{raw_name}'"));
        }

        let namespaced = format!("ext.{ext_id}.{}.{raw_name}", server.name);
        if BUILTIN_TOOL_NAMES.contains(&namespaced.as_str()) {
            return Err(format!(
                "MCP tool '{namespaced}' collides with built-in tool"
            ));
        }
        validate_tool_identifier(&namespaced).map_err(|err| err.to_string())?;
        reject_legacy_ops_api(&namespaced).map_err(|err| err.to_string())?;

        let annotations = raw_tool.get("annotations").unwrap_or(&Value::Null);
        let destructive = annotations
            .get("destructiveHint")
            .or_else(|| annotations.get("destructive_hint"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ro_explicit_false = annotations
            .get("readOnlyHint")
            .or_else(|| annotations.get("read_only_hint"))
            .and_then(Value::as_bool)
            == Some(false);
        let access_mode = if server.read_only_hint && !destructive && !ro_explicit_false {
            ToolAccessMode::ReadOnly
        } else {
            ToolAccessMode::Mutating
        };

        let description = raw_tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = raw_tool
            .get("inputSchema")
            .or_else(|| raw_tool.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));

        let schema = ToolSchema {
            name: namespaced.clone(),
            description: description.clone(),
            access_mode,
            input_schema,
            idempotent: access_mode == ToolAccessMode::ReadOnly,
        };
        let loaded = LoadedToolSchema::from_schema(schema).map_err(|err| err.to_string())?;
        let entry = ToolDirectoryEntry {
            name: namespaced,
            summary: if description.is_empty() {
                format!("MCP tool {raw_name} from {ext_id}/{}", server.name)
            } else {
                description
            },
            access_mode,
            tags: vec![
                "mcp".to_string(),
                format!("ext:{ext_id}"),
                format!("server:{}", server.name),
            ],
        };

        out.push(RegisteredMcpTool {
            extension_id: ext_id.to_string(),
            server_name: server.name.clone(),
            remote_tool_name: raw_name.to_string(),
            loaded,
            entry,
        });
    }
    Ok(out)
}

pub(crate) fn apply_sanitized_env(cmd: &mut Command, env_keys: &[String]) {
    let vars = collect_sanitized_env(env_keys, |k| std::env::var_os(k));
    cmd.env_clear();
    for (k, v) in vars {
        cmd.env(k, v);
    }
}

pub(crate) fn collect_sanitized_env<F>(
    env_keys: &[String],
    lookup: F,
) -> BTreeMap<String, std::ffi::OsString>
where
    F: Fn(&str) -> Option<std::ffi::OsString>,
{
    let mut out = BTreeMap::new();
    for key in BASELINE_ENV_KEYS {
        if let Some(val) = lookup(key) {
            out.insert((*key).to_string(), val);
        }
    }
    for raw_key in env_keys {
        let key = raw_key.trim();
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            continue;
        }
        if is_sensitive_env_key(key) {
            continue;
        }
        if let Some(val) = lookup(key) {
            out.insert(key.to_string(), val);
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn apply_workspace_command_sanitized_env(cmd: &mut Command) {
    let safe_vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(key, _)| !is_sensitive_env_key(&key.to_string_lossy()))
        .collect();
    cmd.env_clear();
    for (k, v) in safe_vars {
        cmd.env(k, v);
    }
}

pub(crate) fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_ENV_EXACT.iter().any(|exact| upper == *exact)
        || SENSITIVE_ENV_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        || SENSITIVE_ENV_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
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

fn extract_mcp_result_text(result: &Value) -> String {
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_string());
            } else {
                parts.push(item.to_string());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
}

/// Applies L0 secret redaction to outbound text returned by MCP servers.
#[must_use]
pub fn redact_mcp_output(input: &str) -> String {
    let mut out = redact_bearer_tokens(input);
    for prefix in ["sk-", "ghp_", "mdcg1.", "tk_", "AKIA"] {
        out = redact_prefixed_tokens(&out, prefix);
    }
    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let lower = input.to_ascii_lowercase();
    while let Some(rel) = lower[cursor..].find("bearer ") {
        let start = cursor + rel;
        let token_start = start + "bearer ".len();
        result.push_str(&input[cursor..token_start]);
        let rest = &input[token_start..];
        let token_len = rest
            .bytes()
            .take_while(|b| {
                !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b',' | b'}' | b')' | b']')
            })
            .count();
        if token_len >= 8 {
            result.push_str("[REDACTED]");
            cursor = token_start + token_len;
        } else {
            result.push_str(&input[token_start..token_start + token_len]);
            cursor = token_start + token_len;
        }
    }
    result.push_str(&input[cursor..]);
    result
}

fn redact_prefixed_tokens(input: &str, prefix: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find(prefix) {
        let start = cursor + rel;
        let prev_is_word = input[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let rest = &input[start..];
        let token_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        let should_redact = !prev_is_word
            && if prefix == "AKIA" {
                token_len == 20
                    && rest[4..20]
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            } else {
                token_len >= prefix.len() + 12
            };
        result.push_str(&input[cursor..start]);
        if should_redact {
            result.push_str("[REDACTED]");
            cursor = start + token_len;
        } else {
            result.push_str(prefix);
            cursor = start + prefix.len();
        }
    }
    result.push_str(&input[cursor..]);
    result
}

fn record_crash_locked(
    state: &mut McpRuntimeState,
    ext_id: &str,
    diagnostic: &str,
) -> McpRestartStatus {
    let policy = state.restart_policy.clone();
    let rec = state
        .restart_states
        .entry(ext_id.to_string())
        .or_insert(ExtensionRestartRecord {
            crash_count: 0,
            last_crash_at: None,
            last_diagnostic: None,
        });
    if let Some(last) = rec.last_crash_at
        && last.elapsed() >= Duration::from_millis(policy.reset_window_ms)
    {
        rec.crash_count = 0;
    }
    rec.crash_count = rec.crash_count.saturating_add(1);
    rec.last_crash_at = Some(Instant::now());
    rec.last_diagnostic = Some(diagnostic.to_string());
    rec.to_status(ext_id, &policy)
}

fn terminate_extension_servers(ext: RunningMcpExtension) {
    terminate_server_map(&ext.servers);
}

fn terminate_server_map(servers: &BTreeMap<String, Arc<Mutex<McpServerProcess>>>) {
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
