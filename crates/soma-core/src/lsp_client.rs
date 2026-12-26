//! Pure-Rust zero-dependency stdio LSP client bridge with post-edit auto-diagnostics.
//!
//! Reuses the same `std::process::Command` `env_clear()` isolation, shell-metacharacter
//! rejection, and process-tree teardown conventions as `mcp_runtime.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::config::{LspConfigV1, LspServerOverride};
use crate::mcp_runtime::{apply_sanitized_env, kill_process_tree};
use crate::sandbox::validate_workspace_rel_path;
use crate::{SHELL_METACHARS, SOMA_CORE_VERSION, SomaError};

/// Default per-request timeout for LSP JSON-RPC calls (10 seconds).
pub const DEFAULT_LSP_TIMEOUT_MS: u64 = 10_000;

/// Hard upper bound for post-edit diagnostic summaries appended to tool output (2 KiB).
pub const MAX_POST_EDIT_DIAGNOSTICS_BYTES: usize = 2_048;

/// Strict timeout budget for auto-discovered post-edit LSP diagnostics (<= 800 ms).
pub const POST_EDIT_AUTO_TIMEOUT_MS: u64 = 800;

/// Maximum diagnostic items appended automatically after an edit.
pub const MAX_POST_EDIT_DIAGNOSTIC_ITEMS: usize = 8;

const MIN_LSP_TIMEOUT_MS: u64 = 100;
const MAX_LSP_TIMEOUT_MS: u64 = 60_000;
const MAX_LSP_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_LSP_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_LSP_STDERR_BYTES: usize = 8 * 1024;
const POST_EDIT_SETTLE_MS: u64 = 250;
const DEFAULT_MAX_DIAGNOSTIC_ITEMS: usize = 50;

/// Supported languages for automatic local LSP discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspLanguage {
    Rust,
    Python,
    TypeScript,
    Go,
}

impl LspLanguage {
    /// Canonical lowercase configuration key for this language.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::TypeScript => "typescript",
            Self::Go => "go",
        }
    }

    /// Parses a language identifier or alias from `.soma/config.json`.
    #[must_use]
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(Self::Rust),
            "python" | "py" => Some(Self::Python),
            "typescript" | "ts" | "javascript" | "js" | "tsx" | "jsx" => Some(Self::TypeScript),
            "go" | "golang" => Some(Self::Go),
            _ => None,
        }
    }

    /// Infers the LSP language from a workspace file path extension.
    #[must_use]
    pub fn from_extension(path: &str) -> Option<Self> {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())?
            .to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "py" | "pyi" => Some(Self::Python),
            "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Some(Self::TypeScript),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    /// LSP `languageId` string sent in `textDocument/didOpen`.
    #[must_use]
    pub fn lsp_language_id(self, path: &str) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Go => "go",
            Self::TypeScript => {
                let ext = Path::new(path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match ext.as_str() {
                    "tsx" => "typescriptreact",
                    "jsx" => "javascriptreact",
                    "js" | "mjs" | "cjs" => "javascript",
                    _ => "typescript",
                }
            }
        }
    }

    /// Default executable and arguments probed when no explicit override is configured.
    #[must_use]
    pub fn default_command_and_args(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Rust => ("rust-analyzer", &[]),
            Self::Python => ("pyright-langserver", &["--stdio"]),
            Self::TypeScript => ("typescript-language-server", &["--stdio"]),
            Self::Go => ("gopls", &[]),
        }
    }

    /// Detects project languages by scanning workspace marker files.
    #[must_use]
    pub fn detect_workspace_languages(root: &Path) -> Vec<Self> {
        let mut langs = BTreeSet::new();
        if root.join("Cargo.toml").is_file() {
            langs.insert(Self::Rust);
        }
        if root.join("pyproject.toml").is_file()
            || root.join("setup.py").is_file()
            || root.join("pyrightconfig.json").is_file()
            || root.join("requirements.txt").is_file()
        {
            langs.insert(Self::Python);
        }
        if root.join("tsconfig.json").is_file() || root.join("package.json").is_file() {
            langs.insert(Self::TypeScript);
        }
        if root.join("go.mod").is_file() {
            langs.insert(Self::Go);
        }
        langs.into_iter().collect()
    }
}

/// Severity classification matching LSP diagnostic severities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspDiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl LspDiagnosticSeverity {
    fn from_lsp_code(code: Option<u64>) -> Self {
        match code {
            Some(1) => Self::Error,
            Some(2) => Self::Warning,
            Some(3) => Self::Information,
            Some(4) => Self::Hint,
            _ => Self::Warning,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "info",
            Self::Hint => "hint",
        }
    }
}

/// Single normalized LSP diagnostic entry scoped to a workspace-relative path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnostic {
    pub path: String,
    pub line: u32,
    pub character: u32,
    pub severity: LspDiagnosticSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
}

/// Single normalized LSP definition/reference location inside the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocation {
    pub path: String,
    pub line: u32,
    pub character: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_character: Option<u32>,
}

/// Result returned by `LspManager::diagnostics`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnosticsReport {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default)]
    pub diagnostics: Vec<LspDiagnostic>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

/// Result returned by `LspManager::definition` and `LspManager::references`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocationsReport {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default)]
    pub locations: Vec<LspLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Debug)]
enum LspError {
    Unavailable(String),
    Timeout(u64),
    Exited(String),
    InvalidFrame(String),
    RpcError(String),
    Io(String),
}

impl LspError {
    fn message(&self) -> String {
        match self {
            Self::Unavailable(msg) => msg.clone(),
            Self::Timeout(ms) => format!("LSP request timed out after {ms}ms; process tree killed"),
            Self::Exited(stderr) if !stderr.is_empty() => {
                format!("LSP server exited unexpectedly: {stderr}")
            }
            Self::Exited(_) => "LSP server exited unexpectedly".to_string(),
            Self::InvalidFrame(msg) => format!("invalid LSP JSON-RPC frame: {msg}"),
            Self::RpcError(msg) => format!("LSP RPC error: {msg}"),
            Self::Io(msg) => format!("LSP I/O error: {msg}"),
        }
    }
}

#[derive(Debug, Clone)]
struct ResolvedServerSpec {
    command: String,
    args: Vec<String>,
    env_keys: Vec<String>,
    timeout_ms: u64,
    explicitly_configured: bool,
}

struct LspServerProcess {
    pid: u32,
    timeout_ms: u64,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: Receiver<Result<Value, String>>,
    stderr_buf: Arc<Mutex<String>>,
    next_id: u64,
    terminated: bool,
    open_versions: BTreeMap<String, i64>,
    diagnostics_cache: BTreeMap<String, Vec<LspDiagnostic>>,
    canon_root: PathBuf,
}

impl std::fmt::Debug for LspServerProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspServerProcess")
            .field("pid", &self.pid)
            .field("timeout_ms", &self.timeout_ms)
            .field("next_id", &self.next_id)
            .field("terminated", &self.terminated)
            .field("open_docs", &self.open_versions.len())
            .field("cached_uris", &self.diagnostics_cache.len())
            .finish()
    }
}

impl Drop for LspServerProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl LspServerProcess {
    fn spawn(canon_root: &Path, spec: &ResolvedServerSpec) -> Result<Self, LspError> {
        let cmd_str = spec.command.trim();
        if cmd_str.is_empty() {
            return Err(LspError::Unavailable("LSP command is empty".to_string()));
        }
        if cmd_str.chars().any(|c| SHELL_METACHARS.contains(&c)) {
            return Err(LspError::Unavailable(format!(
                "LSP command '{cmd_str}' contains forbidden shell metacharacters"
            )));
        }
        if spec.args.iter().any(|arg| arg.contains('\0')) {
            return Err(LspError::Unavailable(
                "LSP arguments contain NUL byte".to_string(),
            ));
        }

        let timeout_ms = spec
            .timeout_ms
            .clamp(MIN_LSP_TIMEOUT_MS, MAX_LSP_TIMEOUT_MS);

        let mut cmd = Command::new(cmd_str);
        cmd.args(&spec.args)
            .current_dir(canon_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_sanitized_env(&mut cmd, &spec.env_keys);

        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                LspError::Unavailable(format!(
                    "language server '{cmd_str}' not found on PATH; install it or override in .soma/config.json"
                ))
            } else {
                LspError::Io(format!("failed spawning LSP '{cmd_str}': {err}"))
            }
        })?;

        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (stdout_tx, stdout_rx) = mpsc::channel();
        if let Some(out) = stdout {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(out);
                loop {
                    match read_lsp_frame(&mut reader, MAX_LSP_FRAME_BYTES) {
                        Ok(None) => break,
                        Ok(Some(value)) => {
                            if stdout_tx.send(Ok(value)).is_err() {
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
                drain_bounded_stderr(err_stream, stderr_target, MAX_LSP_STDERR_BYTES);
            });
        }

        let mut proc = Self {
            pid,
            timeout_ms,
            child,
            stdin,
            stdout_rx,
            stderr_buf,
            next_id: 0,
            terminated: false,
            open_versions: BTreeMap::new(),
            diagnostics_cache: BTreeMap::new(),
            canon_root: canon_root.to_path_buf(),
        };

        let root_uri = path_to_file_uri(canon_root)
            .map_err(|err| LspError::Io(format!("invalid workspace root URI: {err}")))?;
        let init_params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": "axon-soma",
                "version": SOMA_CORE_VERSION,
            },
            "rootUri": root_uri.as_str(),
            "workspaceFolders": [{
                "uri": root_uri.as_str(),
                "name": canon_root.file_name().and_then(|n| n.to_str()).unwrap_or("workspace"),
            }],
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {
                        "relatedInformation": false,
                    },
                    "synchronization": {
                        "didSave": true,
                    },
                    "definition": {
                        "linkSupport": true,
                    },
                    "references": {},
                }
            },
        });
        let _ = proc.send_request("initialize", init_params, Some(timeout_ms))?;
        proc.send_notification("initialized", json!({}))?;
        Ok(proc)
    }

    fn stderr_tail(&self) -> String {
        self.stderr_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string()
    }

    fn write_frame(&mut self, value: &Value) -> Result<(), LspError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(LspError::Exited(self.stderr_tail()));
        };
        let body =
            serde_json::to_vec(value).map_err(|err| LspError::InvalidFrame(err.to_string()))?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        stdin
            .write_all(header.as_bytes())
            .and_then(|()| stdin.write_all(&body))
            .and_then(|()| stdin.flush())
            .map_err(|err| LspError::Exited(format!("{err}; {}", self.stderr_tail())))
    }

    fn send_notification(&mut self, method: &str, params: Value) -> Result<(), LspError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(&msg)
    }

    fn respond_null(&mut self, id: &Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": Value::Null,
        });
        let _ = self.write_frame(&msg);
    }

    fn handle_incoming_non_response(&mut self, msg: &Value) -> Option<String> {
        let method = msg.get("method").and_then(Value::as_str)?;
        if let Some(id) = msg.get("id").filter(|v| !v.is_null()) {
            // Answer server-to-client requests so the LSP server never deadlocks.
            self.respond_null(id);
            return None;
        }
        if method == "textDocument/publishDiagnostics"
            && let Some(params) = msg.get("params")
            && let Some(uri_str) = params.get("uri").and_then(Value::as_str)
        {
            let parsed = parse_published_diagnostics(&self.canon_root, params);
            self.diagnostics_cache.insert(uri_str.to_string(), parsed);
            return Some(uri_str.to_string());
        }
        None
    }

    fn send_request(
        &mut self,
        method: &str,
        params: Value,
        timeout_override_ms: Option<u64>,
    ) -> Result<Value, LspError> {
        if let Some(diag) = self.poll_exited() {
            return Err(LspError::Exited(diag));
        }
        let limit_ms = timeout_override_ms
            .unwrap_or(self.timeout_ms)
            .clamp(MIN_LSP_TIMEOUT_MS, MAX_LSP_TIMEOUT_MS);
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
                return Err(LspError::Timeout(limit_ms));
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(Ok(parsed)) => {
                    let Some(obj) = parsed.as_object() else {
                        self.terminate();
                        return Err(LspError::InvalidFrame(
                            "expected JSON-RPC object frame".to_string(),
                        ));
                    };
                    let has_method = obj.get("method").and_then(Value::as_str).is_some();
                    if has_method {
                        let _ = self.handle_incoming_non_response(&parsed);
                        continue;
                    }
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
                        return Err(LspError::RpcError(format!("[{code}] {message}")));
                    }
                    if let Some(result) = obj.get("result") {
                        return Ok(result.clone());
                    }
                    return Ok(Value::Null);
                }
                Ok(Err(read_err)) => {
                    self.terminate();
                    return Err(LspError::InvalidFrame(read_err));
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.terminate();
                    return Err(LspError::Timeout(limit_ms));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let stderr = self.stderr_tail();
                    self.terminate();
                    return Err(LspError::Exited(stderr));
                }
            }
        }
    }

    fn drain_notifications(&mut self, wait_ms: u64, target_uri: Option<&str>) {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(Ok(parsed)) => {
                    if let Some(uri) = self.handle_incoming_non_response(&parsed)
                        && target_uri.is_some_and(|want| uri == want)
                    {
                        break;
                    }
                }
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                    self.terminate();
                    break;
                }
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }

    fn ensure_document_synced(
        &mut self,
        lang: LspLanguage,
        rel_path: &str,
        abs_path: &Path,
    ) -> Result<String, LspError> {
        let text = fs::read_to_string(abs_path)
            .map_err(|err| LspError::Io(format!("read '{rel_path}' failed: {err}")))?;
        let uri = path_to_file_uri(abs_path)
            .map_err(|err| LspError::Io(format!("file URI failed: {err}")))?;
        let uri_str = uri.to_string();

        if let Some(ver) = self.open_versions.get_mut(&uri_str) {
            *ver += 1;
            let next_ver = *ver;
            self.send_notification(
                "textDocument/didChange",
                json!({
                    "textDocument": {
                        "uri": uri_str,
                        "version": next_ver,
                    },
                    "contentChanges": [{
                        "text": text,
                    }],
                }),
            )?;
            self.send_notification(
                "textDocument/didSave",
                json!({
                    "textDocument": {
                        "uri": uri_str,
                    },
                    "text": text,
                }),
            )?;
        } else {
            self.send_notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri_str,
                        "languageId": lang.lsp_language_id(rel_path),
                        "version": 1,
                        "text": text,
                    },
                }),
            )?;
            self.open_versions.insert(uri_str.clone(), 1);
        }
        Ok(uri_str)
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
        // Best-effort polite LSP shutdown before closing pipes and reaping the tree.
        if self.stdin.is_some() {
            let _ = self.write_frame(&json!({
                "jsonrpc": "2.0",
                "id": 999_999,
                "method": "shutdown",
                "params": Value::Null,
            }));
            let _ = self.write_frame(&json!({
                "jsonrpc": "2.0",
                "method": "exit",
            }));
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

/// Zero-dependency manager for per-language stdio LSP servers bound to one workspace root.
#[derive(Debug)]
pub struct LspManager {
    workspace_root: RwLock<PathBuf>,
    config: RwLock<LspConfigV1>,
    servers: Mutex<BTreeMap<LspLanguage, LspServerProcess>>,
}

impl Drop for LspManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

impl LspManager {
    /// Creates a new [`LspManager`] rooted at `workspace_root`.
    #[must_use]
    pub fn new(workspace_root: PathBuf, config: LspConfigV1) -> Self {
        let canon = fs::canonicalize(&workspace_root).unwrap_or(workspace_root);
        Self {
            workspace_root: RwLock::new(canon),
            config: RwLock::new(config),
            servers: Mutex::new(BTreeMap::new()),
        }
    }

    /// Updates workspace root and shuts down all running language servers.
    pub fn set_workspace_root(&self, new_root: PathBuf) {
        self.shutdown_all();
        let canon = fs::canonicalize(&new_root).unwrap_or(new_root);
        *self.workspace_root.write() = canon;
    }

    /// Replaces LSP configuration and shuts down running language servers so overrides take effect.
    pub fn update_config(&self, config: LspConfigV1) {
        self.shutdown_all();
        *self.config.write() = config;
    }

    /// Returns the OS PIDs of all currently live LSP subprocesses.
    #[must_use]
    pub fn active_pids(&self) -> Vec<u32> {
        let mut servers = self.servers.lock().unwrap_or_else(|e| e.into_inner());
        servers
            .values_mut()
            .filter_map(|proc| proc.poll_exited().is_none().then_some(proc.pid))
            .collect()
    }

    /// Immediately terminates all running LSP subprocesses and reclaims their process trees.
    pub fn shutdown_all(&self) {
        let mut servers = self.servers.lock().unwrap_or_else(|e| e.into_inner());
        let drained: Vec<_> = servers.values_mut().collect();
        for proc in drained {
            proc.terminate();
        }
        servers.clear();
    }

    /// Queries diagnostics for a single file or across active workspace servers.
    pub fn diagnostics(
        &self,
        rel_path: Option<&str>,
        max_items: usize,
    ) -> Result<LspDiagnosticsReport, SomaError> {
        let cfg = self.config.read().clone();
        if !cfg.enabled {
            return Ok(LspDiagnosticsReport {
                available: false,
                language: None,
                diagnostics: Vec::new(),
                truncated: false,
                diagnostic: Some("LSP integration is disabled in .soma/config.json".to_string()),
            });
        }
        let canon_root = self.workspace_root.read().clone();
        let cap = max_items.clamp(1, 200);

        if let Some(rel) = rel_path.map(str::trim).filter(|s| !s.is_empty()) {
            let abs_path = validate_workspace_rel_path(&canon_root, rel, false)?;
            let Some(lang) = LspLanguage::from_extension(rel) else {
                return Ok(LspDiagnosticsReport {
                    available: false,
                    language: None,
                    diagnostics: Vec::new(),
                    truncated: false,
                    diagnostic: Some(format!("no LSP language mapping for '{rel}'")),
                });
            };
            let Some(spec) = resolve_server_spec(&cfg, lang) else {
                return Ok(LspDiagnosticsReport {
                    available: false,
                    language: Some(lang.as_str().to_string()),
                    diagnostics: Vec::new(),
                    truncated: false,
                    diagnostic: Some(format!(
                        "LSP server for '{}' is disabled in configuration",
                        lang.as_str()
                    )),
                });
            };

            let mut servers = self.servers.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = ensure_server_running(&mut servers, &canon_root, lang, &spec) {
                return Ok(LspDiagnosticsReport {
                    available: false,
                    language: Some(lang.as_str().to_string()),
                    diagnostics: Vec::new(),
                    truncated: false,
                    diagnostic: Some(err.message()),
                });
            }
            let Some(proc) = servers.get_mut(&lang) else {
                return Ok(LspDiagnosticsReport {
                    available: false,
                    language: Some(lang.as_str().to_string()),
                    diagnostics: Vec::new(),
                    truncated: false,
                    diagnostic: Some("LSP server failed to start".to_string()),
                });
            };
            let uri_str = match proc.ensure_document_synced(lang, rel, &abs_path) {
                Ok(u) => u,
                Err(err) => {
                    let msg = err.message();
                    proc.terminate();
                    servers.remove(&lang);
                    return Ok(LspDiagnosticsReport {
                        available: false,
                        language: Some(lang.as_str().to_string()),
                        diagnostics: Vec::new(),
                        truncated: false,
                        diagnostic: Some(msg),
                    });
                }
            };
            proc.drain_notifications(POST_EDIT_SETTLE_MS, Some(&uri_str));
            let mut items = proc
                .diagnostics_cache
                .get(&uri_str)
                .cloned()
                .unwrap_or_default();
            let truncated = items.len() > cap;
            items.truncate(cap);
            return Ok(LspDiagnosticsReport {
                available: true,
                language: Some(lang.as_str().to_string()),
                diagnostics: items,
                truncated,
                diagnostic: None,
            });
        }

        // Workspace-wide diagnostic snapshot across detected/configured/online languages.
        let mut target_langs: BTreeSet<LspLanguage> =
            LspLanguage::detect_workspace_languages(&canon_root)
                .into_iter()
                .collect();
        for key in cfg.servers.keys() {
            if let Some(lang) = LspLanguage::parse_str(key) {
                target_langs.insert(lang);
            }
        }
        let mut servers = self.servers.lock().unwrap_or_else(|e| e.into_inner());
        for lang in servers.keys().copied() {
            target_langs.insert(lang);
        }

        if target_langs.is_empty() {
            return Ok(LspDiagnosticsReport {
                available: false,
                language: None,
                diagnostics: Vec::new(),
                truncated: false,
                diagnostic: Some("no supported language detected in workspace".to_string()),
            });
        }

        let mut all = Vec::new();
        let mut any_available = false;
        let mut notes = Vec::new();
        for lang in target_langs {
            let Some(spec) = resolve_server_spec(&cfg, lang) else {
                continue;
            };
            if let Err(err) = ensure_server_running(&mut servers, &canon_root, lang, &spec) {
                notes.push(format!("{}: {}", lang.as_str(), err.message()));
                continue;
            }
            any_available = true;
            if let Some(proc) = servers.get_mut(&lang) {
                proc.drain_notifications(120, None);
                for list in proc.diagnostics_cache.values() {
                    all.extend(list.iter().cloned());
                }
            }
        }
        all.sort_by(|a, b| {
            a.severity
                .cmp(&b.severity)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.character.cmp(&b.character))
        });
        let truncated = all.len() > cap;
        all.truncate(cap);
        Ok(LspDiagnosticsReport {
            available: any_available,
            language: None,
            diagnostics: all,
            truncated,
            diagnostic: (!notes.is_empty()).then(|| notes.join("; ")),
        })
    }

    /// Queries symbol definition locations (1-based `line` and `character`).
    pub fn definition(
        &self,
        rel_path: &str,
        line_1: u32,
        character_1: u32,
    ) -> Result<LspLocationsReport, SomaError> {
        self.query_locations(
            rel_path,
            line_1,
            character_1,
            "textDocument/definition",
            None,
        )
    }

    /// Queries symbol reference locations (1-based `line` and `character`).
    pub fn references(
        &self,
        rel_path: &str,
        line_1: u32,
        character_1: u32,
        include_declaration: bool,
    ) -> Result<LspLocationsReport, SomaError> {
        self.query_locations(
            rel_path,
            line_1,
            character_1,
            "textDocument/references",
            Some(include_declaration),
        )
    }

    fn query_locations(
        &self,
        rel_path: &str,
        line_1: u32,
        character_1: u32,
        method: &str,
        include_declaration: Option<bool>,
    ) -> Result<LspLocationsReport, SomaError> {
        let cfg = self.config.read().clone();
        if !cfg.enabled {
            return Ok(LspLocationsReport {
                available: false,
                language: None,
                locations: Vec::new(),
                diagnostic: Some("LSP integration is disabled in .soma/config.json".to_string()),
            });
        }
        let canon_root = self.workspace_root.read().clone();
        let abs_path = validate_workspace_rel_path(&canon_root, rel_path, false)?;
        let Some(lang) = LspLanguage::from_extension(rel_path) else {
            return Ok(LspLocationsReport {
                available: false,
                language: None,
                locations: Vec::new(),
                diagnostic: Some(format!("no LSP language mapping for '{rel_path}'")),
            });
        };
        let Some(spec) = resolve_server_spec(&cfg, lang) else {
            return Ok(LspLocationsReport {
                available: false,
                language: Some(lang.as_str().to_string()),
                locations: Vec::new(),
                diagnostic: Some(format!(
                    "LSP server for '{}' is disabled in configuration",
                    lang.as_str()
                )),
            });
        };

        let mut servers = self.servers.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = ensure_server_running(&mut servers, &canon_root, lang, &spec) {
            return Ok(LspLocationsReport {
                available: false,
                language: Some(lang.as_str().to_string()),
                locations: Vec::new(),
                diagnostic: Some(err.message()),
            });
        }

        let Some(proc) = servers.get_mut(&lang) else {
            return Ok(LspLocationsReport {
                available: false,
                language: Some(lang.as_str().to_string()),
                locations: Vec::new(),
                diagnostic: Some("LSP server failed to start".to_string()),
            });
        };
        let uri_str = match proc.ensure_document_synced(lang, rel_path, &abs_path) {
            Ok(u) => u,
            Err(err) => {
                let msg = err.message();
                proc.terminate();
                servers.remove(&lang);
                return Ok(LspLocationsReport {
                    available: false,
                    language: Some(lang.as_str().to_string()),
                    locations: Vec::new(),
                    diagnostic: Some(msg),
                });
            }
        };

        let mut params = json!({
            "textDocument": { "uri": uri_str },
            "position": {
                "line": line_1.saturating_sub(1),
                "character": character_1.saturating_sub(1),
            },
        });
        if let Some(inc) = include_declaration {
            params["context"] = json!({ "includeDeclaration": inc });
        }

        match proc.send_request(method, params, Some(spec.timeout_ms)) {
            Ok(result) => Ok(LspLocationsReport {
                available: true,
                language: Some(lang.as_str().to_string()),
                locations: parse_lsp_locations(&canon_root, &result),
                diagnostic: None,
            }),
            Err(err) => {
                let msg = err.message();
                proc.terminate();
                servers.remove(&lang);
                Ok(LspLocationsReport {
                    available: false,
                    language: Some(lang.as_str().to_string()),
                    locations: Vec::new(),
                    diagnostic: Some(msg),
                })
            }
        }
    }

    /// Pushes `didOpen`/`didChange` notifications for recently edited files and returns a
    /// compact diagnostic summary capped at [`MAX_POST_EDIT_DIAGNOSTIC_ITEMS`] items and
    /// [`MAX_POST_EDIT_DIAGNOSTICS_BYTES`] (2 KiB).
    ///
    /// Returns `None` (0 extra bytes) when there are 0 errors/warnings, LSP is disabled, or no
    /// matching binary is available. Auto-discovered servers run under a strict
    /// [`POST_EDIT_AUTO_TIMEOUT_MS`] (`<= 800ms`) budget so edits are never blocked.
    #[must_use]
    pub fn notify_files_changed_and_collect(&self, rel_paths: &[String]) -> Option<String> {
        let cfg = self.config.read().clone();
        if !cfg.enabled || !cfg.post_edit_diagnostics || rel_paths.is_empty() {
            return None;
        }
        let canon_root = self.workspace_root.read().clone();
        let mut servers = self.servers.lock().unwrap_or_else(|e| e.into_inner());
        let mut collected: Vec<LspDiagnostic> = Vec::new();
        let auto_deadline = Instant::now() + Duration::from_millis(POST_EDIT_AUTO_TIMEOUT_MS);

        for rel in rel_paths {
            let Some(lang) = LspLanguage::from_extension(rel) else {
                continue;
            };
            let Some(mut spec) = resolve_server_spec(&cfg, lang) else {
                continue;
            };
            let is_live = servers
                .get_mut(&lang)
                .is_some_and(|proc| proc.poll_exited().is_none());
            if !is_live && !spec.explicitly_configured {
                if !is_default_binary_available(&spec.command) {
                    continue;
                }
                let remaining_ms = auto_deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64;
                if remaining_ms < MIN_LSP_TIMEOUT_MS {
                    continue;
                }
                spec.timeout_ms = spec
                    .timeout_ms
                    .min(remaining_ms)
                    .min(POST_EDIT_AUTO_TIMEOUT_MS);
            }
            let Ok(abs_path) = validate_workspace_rel_path(&canon_root, rel, false) else {
                continue;
            };
            if ensure_server_running(&mut servers, &canon_root, lang, &spec).is_err() {
                continue;
            }
            let Some(proc) = servers.get_mut(&lang) else {
                continue;
            };
            let uri_str = match proc.ensure_document_synced(lang, rel, &abs_path) {
                Ok(u) => u,
                Err(_) => {
                    proc.terminate();
                    servers.remove(&lang);
                    continue;
                }
            };
            let settle_ms = if spec.explicitly_configured {
                POST_EDIT_SETTLE_MS
            } else {
                auto_deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u128::from(POST_EDIT_SETTLE_MS)) as u64
            };
            if settle_ms > 0 {
                proc.drain_notifications(settle_ms, Some(&uri_str));
            }
            if let Some(diags) = proc.diagnostics_cache.get(&uri_str) {
                for d in diags.iter().filter(|d| {
                    matches!(
                        d.severity,
                        LspDiagnosticSeverity::Error | LspDiagnosticSeverity::Warning
                    )
                }) {
                    collected.push(d.clone());
                }
            }
        }

        if collected.is_empty() {
            return None;
        }
        collected.sort_by(|a, b| {
            a.severity
                .cmp(&b.severity)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.character.cmp(&b.character))
        });
        let total = collected.len();
        let mut lines: Vec<String> = collected
            .into_iter()
            .take(MAX_POST_EDIT_DIAGNOSTIC_ITEMS)
            .map(|d| {
                let code_part = d
                    .code
                    .as_deref()
                    .map(|c| format!(" [{c}]"))
                    .unwrap_or_default();
                format!(
                    "{}:{}:{}: {}{code_part}: {}",
                    d.path,
                    d.line,
                    d.character,
                    d.severity.as_str(),
                    d.message
                )
            })
            .collect();
        if total > MAX_POST_EDIT_DIAGNOSTIC_ITEMS {
            lines.push(format!(
                "... (+{} more diagnostic(s))",
                total - MAX_POST_EDIT_DIAGNOSTIC_ITEMS
            ));
        }
        Some(truncate_utf8_with_marker(
            &lines.join("\n"),
            MAX_POST_EDIT_DIAGNOSTICS_BYTES,
        ))
    }

    /// Formats diagnostics report for compact LLM consumption.
    #[must_use]
    pub fn format_diagnostics_report(report: &LspDiagnosticsReport) -> String {
        if !report.available {
            return report
                .diagnostic
                .clone()
                .unwrap_or_else(|| "LSP server unavailable".to_string());
        }
        if report.diagnostics.is_empty() {
            return "No LSP diagnostics.".to_string();
        }
        let mut lines: Vec<String> = report
            .diagnostics
            .iter()
            .take(DEFAULT_MAX_DIAGNOSTIC_ITEMS)
            .map(|d| {
                let code = d
                    .code
                    .as_deref()
                    .map(|c| format!(" [{c}]"))
                    .unwrap_or_default();
                format!(
                    "{}:{}:{}: {}{code}: {}",
                    d.path,
                    d.line,
                    d.character,
                    d.severity.as_str(),
                    d.message
                )
            })
            .collect();
        if report.truncated {
            lines.push("... [diagnostics truncated]".to_string());
        }
        lines.join("\n")
    }
}

fn is_default_binary_available(cmd: &str) -> bool {
    static CACHE: std::sync::OnceLock<Mutex<BTreeMap<String, bool>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&cached) = guard.get(cmd)
    {
        return cached;
    }
    let found = std::env::var_os("PATH").is_some_and(|path_os| {
        for dir in std::env::split_paths(&path_os) {
            if dir.join(cmd).is_file() {
                return true;
            }
            #[cfg(windows)]
            for ext in ["exe", "cmd", "bat"] {
                if dir.join(format!("{cmd}.{ext}")).is_file() {
                    return true;
                }
            }
        }
        false
    });
    if let Ok(mut guard) = cache.lock() {
        guard.insert(cmd.to_string(), found);
    }
    found
}

fn resolve_server_spec(cfg: &LspConfigV1, lang: LspLanguage) -> Option<ResolvedServerSpec> {
    let default_timeout = cfg.request_timeout_ms.unwrap_or(DEFAULT_LSP_TIMEOUT_MS);
    if let Some(ov) = lookup_override(&cfg.servers, lang) {
        return ov.enabled.then(|| ResolvedServerSpec {
            command: ov.command.clone(),
            args: ov.args.clone(),
            env_keys: ov.env_keys.clone(),
            timeout_ms: ov.timeout_ms.unwrap_or(default_timeout),
            explicitly_configured: true,
        });
    }
    let (cmd, args) = lang.default_command_and_args();
    Some(ResolvedServerSpec {
        command: cmd.to_string(),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        env_keys: Vec::new(),
        timeout_ms: default_timeout,
        explicitly_configured: false,
    })
}

fn lookup_override(
    overrides: &BTreeMap<String, LspServerOverride>,
    lang: LspLanguage,
) -> Option<&LspServerOverride> {
    overrides.get(lang.as_str()).or_else(|| {
        overrides
            .iter()
            .find(|(k, _)| LspLanguage::parse_str(k) == Some(lang))
            .map(|(_, v)| v)
    })
}

fn ensure_server_running(
    servers: &mut BTreeMap<LspLanguage, LspServerProcess>,
    canon_root: &Path,
    lang: LspLanguage,
    spec: &ResolvedServerSpec,
) -> Result<(), LspError> {
    if let Some(existing) = servers.get_mut(&lang) {
        if existing.poll_exited().is_none() {
            return Ok(());
        }
        existing.terminate();
        servers.remove(&lang);
    }
    let proc = LspServerProcess::spawn(canon_root, spec)?;
    servers.insert(lang, proc);
    Ok(())
}

fn read_lsp_frame<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Option<Value>, String> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    let mut saw_any_header = false;

    loop {
        line.clear();
        let n = read_header_line_bounded(reader, &mut line, MAX_LSP_HEADER_LINE_BYTES)?;
        if n == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err("unexpected EOF inside LSP frame headers".to_string());
        }
        saw_any_header = true;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let parsed = val
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("invalid Content-Length header '{val}'"))?;
            if parsed > max_bytes {
                return Err(format!("LSP frame size {parsed} exceeds {max_bytes} bytes"));
            }
            content_length = Some(parsed);
        }
    }

    let len = content_length.ok_or_else(|| "missing Content-Length header".to_string())?;
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .map_err(|err| format!("failed reading LSP body: {err}"))?;
    serde_json::from_slice(&body).map(Some).map_err(|err| {
        let preview = String::from_utf8_lossy(&body[..body.len().min(120)]);
        format!("malformed LSP JSON payload ({err}): {preview}")
    })
}

fn read_header_line_bounded<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> Result<usize, String> {
    let mut buf = Vec::new();
    loop {
        let avail = reader
            .fill_buf()
            .map_err(|err| format!("LSP stdout read failed: {err}"))?;
        if avail.is_empty() {
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                return Err(format!("LSP header line exceeded {max_bytes} bytes"));
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        }
        let len = avail.len();
        if buf.len() + len > max_bytes {
            return Err(format!("LSP header line exceeded {max_bytes} bytes"));
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
    let count = buf.len();
    *out = String::from_utf8(buf).map_err(|err| format!("non-UTF8 LSP header: {err}"))?;
    Ok(count)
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
                    *target.lock().unwrap_or_else(|e| e.into_inner()) =
                        String::from_utf8_lossy(&captured).into_owned();
                }
            }
            Err(_) => break,
        }
    }
}

fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

fn path_to_file_uri(abs_path: &Path) -> Result<Url, String> {
    let clean = strip_windows_verbatim_prefix(abs_path);
    Url::from_file_path(&clean)
        .map_err(|()| format!("cannot convert '{}' to file URI", clean.display()))
}

fn uri_to_workspace_rel(canon_root: &Path, uri_str: &str) -> Option<String> {
    let url = Url::parse(uri_str).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    let target_path = url.to_file_path().ok()?;
    let canon_target = fs::canonicalize(&target_path).ok()?;
    let rel = canon_target.strip_prefix(canon_root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

fn parse_published_diagnostics(canon_root: &Path, params: &Value) -> Vec<LspDiagnostic> {
    let Some(uri_str) = params.get("uri").and_then(Value::as_str) else {
        return Vec::new();
    };
    let Some(rel_path) = uri_to_workspace_rel(canon_root, uri_str) else {
        return Vec::new();
    };
    let Some(arr) = params.get("diagnostics").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(message) = item.get("message").and_then(Value::as_str) else {
            continue;
        };
        let start = item.pointer("/range/start");
        let line = start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32
            + 1;
        let character = start
            .and_then(|s| s.get("character"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32
            + 1;
        let severity =
            LspDiagnosticSeverity::from_lsp_code(item.get("severity").and_then(Value::as_u64));
        let code = item.get("code").and_then(|c| {
            c.as_str()
                .map(ToString::to_string)
                .or_else(|| c.as_i64().map(|n| n.to_string()))
        });
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        out.push(LspDiagnostic {
            path: rel_path.clone(),
            line,
            character,
            severity,
            code,
            source,
            message: message.to_string(),
        });
    }
    out
}

fn parse_lsp_locations(canon_root: &Path, result: &Value) -> Vec<LspLocation> {
    let mut out = Vec::new();
    match result {
        Value::Null => {}
        Value::Object(_) => {
            if let Some(loc) = parse_single_location(canon_root, result) {
                out.push(loc);
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(loc) = parse_single_location(canon_root, item) {
                    out.push(loc);
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_single_location(canon_root: &Path, item: &Value) -> Option<LspLocation> {
    let uri_str = item
        .get("uri")
        .or_else(|| item.get("targetUri"))
        .and_then(Value::as_str)?;
    let rel_path = uri_to_workspace_rel(canon_root, uri_str)?;
    let range = item
        .get("range")
        .or_else(|| item.get("targetSelectionRange"))
        .or_else(|| item.get("targetRange"))?;
    let start = range.get("start")?;
    let line = start.get("line").and_then(Value::as_u64)? as u32 + 1;
    let character = start.get("character").and_then(Value::as_u64)? as u32 + 1;
    let end = range.get("end");
    let end_line = end
        .and_then(|e| e.get("line"))
        .and_then(Value::as_u64)
        .map(|n| n as u32 + 1);
    let end_character = end
        .and_then(|e| e.get("character"))
        .and_then(Value::as_u64)
        .map(|n| n as u32 + 1);
    Some(LspLocation {
        path: rel_path,
        line,
        character,
        end_line,
        end_character,
    })
}

fn truncate_utf8_with_marker(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const MARKER: &str = "\n... [truncated]";
    if max_bytes <= MARKER.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - MARKER.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(MARKER);
    out
}
