//! Pure-Rust, pluggable operations adapter (`axon-ops-adapter`) for Axon.
//!
//! Defines sync capability/execution traits, legacy API rejection, JSON-RPC
//! transport contracts, deterministic mock/disabled providers, and runtime
//! provider hot-swapping so external ops backends stay replaceable.

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;

use axon_protocol::{ExecDecision, ProtocolVersion, ToolAccessMode, ToolCallRequest, ToolSchema};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Canonical ops-adapter wire protocol version.
pub const OPS_PROTOCOL_VERSION: &str = "1.0.0";

/// Errors returned by `axon-ops-adapter` traits and contracts.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OpsError {
    #[error("forbidden legacy ops API: '{0}'")]
    LegacyApiForbidden(String),
    #[error("incompatible ops protocol: expected {expected}, got {actual}")]
    IncompatibleProtocol { expected: String, actual: String },
    #[error("execution policy denied tool '{tool}': {reason}")]
    PolicyDenied { tool: String, reason: String },
    #[error("ops provider is disabled")]
    ProviderDisabled,
    #[error("result handle not found: '{0}'")]
    ResultNotFound(String),
    #[error("unknown tool: '{0}'")]
    UnknownTool(String),
    #[error("invalid ops request: {0}")]
    InvalidRequest(String),
}

/// Rejects forbidden legacy ops APIs: `FastCtx` (case-insensitive), `background`, and `ops_job_*`.
pub fn reject_legacy_ops_api(name: &str) -> Result<(), OpsError> {
    let lower = name.trim().to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| *c != '_' && *c != '-').collect();
    if compact == "fastctx"
        || lower.contains("fastctx")
        || lower.contains("fast_ctx")
        || lower == "background"
        || lower.starts_with("ops_job_")
    {
        return Err(OpsError::LegacyApiForbidden(name.to_string()));
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Compact directory listing entry (intentionally omits full JSON schema).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDirectoryEntry {
    pub name: String,
    pub summary: String,
    pub access_mode: ToolAccessMode,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Canonical tool schema bundled with its SHA-256 content digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadedToolSchema {
    pub schema: ToolSchema,
    pub schema_sha256: String,
}

impl LoadedToolSchema {
    /// Creates a [`LoadedToolSchema`] after validating against legacy APIs.
    pub fn from_schema(schema: ToolSchema) -> Result<Self, OpsError> {
        reject_legacy_ops_api(&schema.name)?;
        let raw = serde_json::to_vec(&schema)
            .map_err(|e| OpsError::InvalidRequest(format!("schema serialization failed: {e}")))?;
        Ok(Self {
            schema,
            schema_sha256: sha256_hex(&raw),
        })
    }
}

/// Content-addressed handle for offloaded tool results.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResultHandle {
    pub id: String,
    pub byte_len: usize,
    pub sha256: String,
}

/// Transport mode used to talk to an ops provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpsTransportKind {
    InProcessMock,
    LocalWorkspace,
    Disabled,
    ExternalProcessStdio,
}

/// External stdio process specification for out-of-process ops providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpsProcessSpec {
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub timeout_ms: u64,
}

/// JSON-RPC 2.0 request envelope for ops transports (validated against legacy APIs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpsJsonRpcRequest {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    pub method: String,
    pub params: serde_json::Value,
}

impl OpsJsonRpcRequest {
    /// Constructs and validates a JSON-RPC 2.0 request against forbidden legacy APIs.
    pub fn new(
        id: serde_json::Value,
        method: impl Into<String>,
        params: serde_json::Value,
    ) -> Result<Self, OpsError> {
        let req = Self {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.into(),
            params,
        };
        req.validate()?;
        Ok(req)
    }

    /// Validates `method` and any nested `tool_name` parameter against legacy APIs.
    pub fn validate(&self) -> Result<(), OpsError> {
        reject_legacy_ops_api(&self.method)?;
        if let Some(tool) = self.params.get("tool_name").and_then(|v| v.as_str()) {
            reject_legacy_ops_api(tool)?;
        }
        Ok(())
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpsJsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// JSON-RPC 2.0 response envelope for ops transports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpsJsonRpcResponse {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<OpsJsonRpcError>,
}

/// Capability report returned by [`CapabilityProbe::probe_capabilities`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpsCapabilities {
    pub provider_name: String,
    pub transport: OpsTransportKind,
    pub protocol_version: ProtocolVersion,
    pub supports_result_offload: bool,
    pub max_concurrency: usize,
}

/// 1. Compact tool directory discovery without loading full schemas.
pub trait ToolDirectory: Send + Sync {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError>;
    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError>;
}

/// 2. On-demand canonical schema loader with SHA-256 digests.
pub trait SchemaLoader: Send + Sync {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError>;
}

/// 3. Out-of-band result store for offloading large tool outputs.
pub trait ResultStore: Send + Sync {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError>;
    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError>;
    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError>;
}

/// 4. Provider capability probe.
pub trait CapabilityProbe: Send + Sync {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError>;
}

/// 5. Execution policy evaluated before every tool invocation.
pub trait ExecutorPolicy: Send + Sync {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision;
}

/// Combined pluggable ops provider supertrait registered in [`OpsProviderRegistry`].
pub trait OpsProvider:
    ToolDirectory
    + SchemaLoader
    + ResultStore
    + CapabilityProbe
    + ExecutorPolicy
    + fmt::Debug
    + Send
    + Sync
{
}

impl<T> OpsProvider for T where
    T: ToolDirectory
        + SchemaLoader
        + ResultStore
        + CapabilityProbe
        + ExecutorPolicy
        + fmt::Debug
        + Send
        + Sync
{
}

/// Session policy for approving mutating tool calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    PlanOnly,
    #[default]
    SafeAuto,
    AutoEdit,
    AskAll,
}

impl PermissionMode {
    /// Accepts canonical names and short aliases.
    #[must_use]
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "plan_only" | "plan" => Some(Self::PlanOnly),
            "safe_auto" | "safe" => Some(Self::SafeAuto),
            "auto_edit" | "edit" => Some(Self::AutoEdit),
            "ask_all" | "ask" => Some(Self::AskAll),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlanOnly => "plan_only",
            Self::SafeAuto => "safe_auto",
            Self::AutoEdit => "auto_edit",
            Self::AskAll => "ask_all",
        }
    }
}

/// Default command prefixes eligible for automatic approval in safe_auto mode.
pub const DEFAULT_SAFE_COMMAND_PREFIXES: &[&str] = &[
    "cargo check",
    "cargo test",
    "cargo clippy",
    "cargo fmt --all -- --check",
    "cargo fmt --check",
    "pytest",
    "python -m pytest",
    "python3 -m pytest",
    "py -m pytest",
    "python -m unittest",
    "python3 -m unittest",
    "py -m unittest",
    "python -m py_compile",
    "python3 -m py_compile",
    "node --test",
    "node --check",
    "npm test",
    "go test",
    "go vet",
    "git status",
    "git diff",
    "git log",
    "git branch",
    "git show",
    "git rev-parse",
    "rg",
    "ls",
    "dir",
    "pwd",
];

#[must_use]
pub fn default_safe_command_prefixes() -> Vec<String> {
    DEFAULT_SAFE_COMMAND_PREFIXES
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Checks whole command tokens, not shell semantics. This is not a sandbox.
#[must_use]
pub fn is_safe_auto_command(command: &str, allowed_prefixes: &[String]) -> bool {
    if command.contains(['|', '&', ';', '>', '<', '`', '$', '\n', '\r', '\0']) {
        return false;
    }
    let tokens: Vec<_> = command.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    let git_branch = tokens.starts_with(&["git", "branch"]);
    for &token in &tokens {
        let flag = token.split_once('=').map_or(token, |(name, _)| name);
        if matches!(
            flag,
            "--output" | "--fix" | "--delete" | "--ext-diff" | "--exec" | "--replace"
        ) || (tokens[0] == "git" && flag == "-c")
        {
            return false;
        }
        if git_branch
            && matches!(
                flag,
                "-D" | "-d" | "-m" | "-M" | "--move" | "-C" | "--copy" | "--force" | "-f"
            )
        {
            return false;
        }
    }
    // Comparing token slices normalizes whitespace and enforces a word boundary.
    allowed_prefixes.iter().any(|prefix| {
        let words: Vec<_> = prefix.split_whitespace().collect();
        !words.is_empty() && tokens.starts_with(&words)
    })
}

/// Project-level persisted permission rules evaluated by [`RuleBasedExecutorPolicy`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePermissionRules {
    #[serde(default)]
    pub allow_tools: Vec<String>,
    #[serde(default)]
    pub deny_tools: Vec<String>,
    #[serde(default)]
    pub allow_command_prefixes: Vec<String>,
    #[serde(default)]
    pub deny_command_prefixes: Vec<String>,
    #[serde(default)]
    pub allow_write_globs: Vec<String>,
    #[serde(default)]
    pub deny_write_globs: Vec<String>,
}

impl WorkspacePermissionRules {
    /// Returns `true` when no allow or deny rules are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.allow_tools.is_empty()
            && self.deny_tools.is_empty()
            && self.allow_command_prefixes.is_empty()
            && self.deny_command_prefixes.is_empty()
            && self.allow_write_globs.is_empty()
            && self.deny_write_globs.is_empty()
    }
}

/// Rule-based implementation of [`ExecutorPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleBasedExecutorPolicy {
    pub deny_tools: BTreeSet<String>,
    pub allow_tools: BTreeSet<String>,
    pub prompt_on_mutating: bool,
    pub permission_mode: PermissionMode,
    pub safe_command_prefixes: Vec<String>,
    pub workspace_rules: WorkspacePermissionRules,
}

impl Default for RuleBasedExecutorPolicy {
    fn default() -> Self {
        Self {
            deny_tools: BTreeSet::new(),
            allow_tools: BTreeSet::new(),
            prompt_on_mutating: true,
            permission_mode: PermissionMode::default(),
            safe_command_prefixes: default_safe_command_prefixes(),
            workspace_rules: WorkspacePermissionRules::default(),
        }
    }
}

impl ExecutorPolicy for RuleBasedExecutorPolicy {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        self.evaluate_with_mode(call, self.permission_mode)
    }
}

fn is_env_assignment_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn split_command_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let bytes = command.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let step = match bytes[i] {
            b'&' if i + 1 < bytes.len() && bytes[i + 1] == b'&' => 2,
            b'|' if i + 1 < bytes.len() && bytes[i + 1] == b'|' => 2,
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'(' => 2,
            b';' | b'|' | b'\n' | b'\r' | b'\0' | b'`' | b'(' | b')' => 1,
            _ => 0,
        };
        if step > 0 {
            if start < i {
                segments.push(&command[start..i]);
            }
            i += step;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < command.len() {
        segments.push(&command[start..]);
    }
    segments
}

fn next_word_span(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(idx) => Some((&s[..idx], &s[idx..])),
        None => Some((s, "")),
    }
}

fn strip_token_quotes(token: &str) -> &str {
    token.trim_matches(|c| c == '"' || c == '\'')
}

fn normalize_subcommand_tokens(segment: &str) -> Vec<String> {
    let mut rest = segment;
    loop {
        rest = rest.trim_start();
        let trimmed_quotes = rest.trim_start_matches(['"', '\'']);
        if trimmed_quotes.len() != rest.len() {
            rest = trimmed_quotes;
            continue;
        }
        if rest.is_empty() {
            break;
        }

        // Strip leading env assignments such as `FOO=1` or `FOO="bar baz"`.
        if let Some((word, after_word)) = next_word_span(rest) {
            if let Some(eq_pos) = word.find('=') {
                let name = &word[..eq_pos];
                if is_env_assignment_name(name) {
                    let after_eq = &rest[eq_pos + 1..];
                    if let Some(quote) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'')
                    {
                        let inner = &after_eq[quote.len_utf8()..];
                        if let Some(close_idx) = inner.find(quote) {
                            rest = &inner[close_idx + quote.len_utf8()..];
                            continue;
                        }
                    }
                    rest = after_word;
                    continue;
                }
            }

            let lower = strip_token_quotes(word).to_ascii_lowercase();
            match lower.as_str() {
                "sudo" => {
                    rest = after_word;
                    // Skip common sudo flags such as `-E`, `-n`, `-H`, `-u <user>`.
                    while let Some((flag, after_flag)) = next_word_span(rest) {
                        let clean = strip_token_quotes(flag);
                        if matches!(clean, "-u" | "-g" | "-C" | "-p" | "-t") {
                            if let Some((_, after_arg)) = next_word_span(after_flag) {
                                rest = after_arg;
                                continue;
                            }
                        } else if clean.starts_with('-') && clean.len() > 1 {
                            rest = after_flag;
                            continue;
                        }
                        break;
                    }
                    continue;
                }
                "env" => {
                    rest = after_word;
                    while let Some((flag, after_flag)) = next_word_span(rest) {
                        let clean = strip_token_quotes(flag);
                        if clean == "-u" {
                            if let Some((_, after_arg)) = next_word_span(after_flag) {
                                rest = after_arg;
                                continue;
                            }
                        } else if clean.starts_with('-') && clean.len() > 1 {
                            rest = after_flag;
                            continue;
                        }
                        break;
                    }
                    continue;
                }
                "cmd" | "cmd.exe" => {
                    if let Some((next_w, after_next)) = next_word_span(after_word) {
                        let next_lower = strip_token_quotes(next_w).to_ascii_lowercase();
                        if matches!(next_lower.as_str(), "/c" | "/k") {
                            rest = after_next;
                            continue;
                        }
                    }
                }
                "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => {
                    if let Some((next_w, after_next)) = next_word_span(after_word) {
                        let next_lower = strip_token_quotes(next_w).to_ascii_lowercase();
                        if matches!(next_lower.as_str(), "-c" | "-command") {
                            rest = after_next;
                            continue;
                        }
                    }
                }
                "sh" | "bash" | "zsh" | "dash" => {
                    if let Some((next_w, after_next)) = next_word_span(after_word) {
                        let next_lower = strip_token_quotes(next_w).to_ascii_lowercase();
                        if matches!(next_lower.as_str(), "-c" | "-lc") {
                            rest = after_next;
                            continue;
                        }
                    }
                }
                _ => {}
            }
        }
        break;
    }

    rest.split_whitespace()
        .map(strip_token_quotes)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

fn is_builtin_dangerous_subcommand(tokens: &[String]) -> Option<&'static str> {
    let first = tokens.first()?.to_ascii_lowercase();
    if first == "rm" {
        let mut recursive = false;
        let mut force = false;
        for token in &tokens[1..] {
            if token == "--" {
                break;
            }
            if token == "--recursive" {
                recursive = true;
            } else if token == "--force" {
                force = true;
            } else if token.starts_with('-') && !token.starts_with("--") {
                if token.chars().skip(1).any(|c| c == 'r' || c == 'R') {
                    recursive = true;
                }
                if token.chars().skip(1).any(|c| c == 'f') {
                    force = true;
                }
            }
        }
        if recursive && force {
            return Some("rm -rf");
        }
    }

    if first == "git"
        && tokens
            .get(1)
            .is_some_and(|t| t.eq_ignore_ascii_case("push"))
    {
        for token in &tokens[2..] {
            let flag = token.split_once('=').map_or(token.as_str(), |(n, _)| n);
            if flag == "--force" {
                return Some("git push --force");
            }
            if flag == "-f" {
                return Some("git push -f");
            }
        }
    }

    None
}

fn match_denied_command(command: &str, deny_prefixes: &[String]) -> Option<String> {
    let parsed_prefixes: Vec<(&str, Vec<&str>)> = deny_prefixes
        .iter()
        .filter_map(|raw| {
            let words: Vec<&str> = raw.split_whitespace().collect();
            (!words.is_empty()).then_some((raw.as_str(), words))
        })
        .collect();

    for segment in split_command_segments(command) {
        let tokens = normalize_subcommand_tokens(segment);
        if tokens.is_empty() {
            continue;
        }
        for &(raw, ref words) in &parsed_prefixes {
            if tokens.len() >= words.len()
                && tokens
                    .iter()
                    .zip(words.iter())
                    .all(|(tok, pat)| tok.eq_ignore_ascii_case(pat))
            {
                return Some(format!("command matches denied prefix '{raw}'"));
            }
        }
        if let Some(keyword) = is_builtin_dangerous_subcommand(&tokens) {
            return Some(format!("command contains dangerous operation '{keyword}'"));
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
enum GlobToken {
    AnyPath,
    DoubleStar,
    Star,
    Question,
    Literal(char),
}

fn normalize_glob_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    let mut out = String::with_capacity(s.len());
    let mut prev_slash = false;
    for ch in s.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    out
}

fn compile_glob_tokens(pattern: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            while i < chars.len() && chars[i] == '*' {
                i += 1;
            }
            if i < chars.len() && chars[i] == '/' {
                tokens.push(GlobToken::AnyPath);
                i += 1;
            } else {
                tokens.push(GlobToken::DoubleStar);
            }
        } else if chars[i] == '*' {
            tokens.push(GlobToken::Star);
            i += 1;
        } else if chars[i] == '?' {
            tokens.push(GlobToken::Question);
            i += 1;
        } else {
            tokens.push(GlobToken::Literal(chars[i]));
            i += 1;
        }
    }
    tokens
}

fn glob_matches(pattern: &str, path: &str) -> bool {
    let norm_pat = normalize_glob_path(pattern);
    if norm_pat.is_empty() {
        return false;
    }
    let norm_path = normalize_glob_path(path);
    let tokens = compile_glob_tokens(&norm_pat);
    let text: Vec<char> = norm_path.chars().collect();
    let n = text.len();

    let mut dp = vec![false; n + 1];
    dp[0] = true;

    for token in tokens {
        let mut next = vec![false; n + 1];
        match token {
            GlobToken::Literal(c) => {
                for j in 0..n {
                    if dp[j] && text[j] == c {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::Question => {
                for j in 0..n {
                    if dp[j] && text[j] != '/' {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::Star => {
                for j in 0..=n {
                    if dp[j] {
                        next[j] = true;
                    }
                    if j > 0 && next[j - 1] && text[j - 1] != '/' {
                        next[j] = true;
                    }
                }
            }
            GlobToken::DoubleStar => {
                let mut seen = false;
                for j in 0..=n {
                    if dp[j] {
                        seen = true;
                    }
                    next[j] = seen;
                }
            }
            GlobToken::AnyPath => {
                let mut seen = false;
                for j in 0..=n {
                    if dp[j] {
                        next[j] = true;
                        seen = true;
                    }
                    if seen && j > 0 && text[j - 1] == '/' {
                        next[j] = true;
                    }
                }
            }
        }
        dp = next;
    }

    dp[n]
}

fn is_mutating_file_tool(call: &ToolCallRequest) -> bool {
    call.access_mode == ToolAccessMode::Mutating
        && matches!(
            call.tool_name.as_str(),
            "edit_file"
                | "write_file"
                | "multi_replace"
                | "create_file"
                | "delete_file"
                | "remove_file"
                | "patch_file"
                | "apply_patch"
                | "rename_file"
                | "move_file"
        )
}

fn extract_write_path(arguments: &serde_json::Value) -> Option<&str> {
    arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(|v| v.as_str())
}

fn is_protected_remove_path(path: Option<&str>) -> bool {
    let Some(raw) = path else {
        return false;
    };
    raw.replace('\\', "/")
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case(".git") || seg.eq_ignore_ascii_case(".soma"))
}

impl RuleBasedExecutorPolicy {
    /// Stores project-level workspace rules while preserving legacy `allow_tools`/`deny_tools`.
    pub fn apply_workspace_rules(&mut self, rules: WorkspacePermissionRules) {
        self.workspace_rules = rules;
    }

    /// Returns the active project-level workspace permission rules.
    #[must_use]
    pub fn workspace_rules(&self) -> &WorkspacePermissionRules {
        &self.workspace_rules
    }

    /// Evaluates a single call without changing the configured session mode.
    ///
    /// Strict precedence:
    /// 1. Legacy ops API rejection
    /// 2. Explicit deny rules (`deny_tools`, `deny_command_prefixes` + dangerous command chaining, `deny_write_globs`)
    /// 3. `PermissionMode::PlanOnly` for mutating calls
    /// 4. Explicit allow rules (`allow_tools`, `allow_command_prefixes`, `allow_write_globs`)
    /// 5. `PermissionMode` defaults
    pub fn evaluate_with_mode(&self, call: &ToolCallRequest, mode: PermissionMode) -> ExecDecision {
        // 1. Legacy ops APIs are always forbidden.
        if let Err(err) = reject_legacy_ops_api(&call.tool_name) {
            return ExecDecision::Deny {
                reason: err.to_string(),
            };
        }

        // 2. Explicit deny rules (cannot be bypassed by AutoEdit, allow_*, or prompt_on_mutating = false).
        if self.deny_tools.contains(&call.tool_name)
            || self
                .workspace_rules
                .deny_tools
                .iter()
                .any(|t| t.trim() == call.tool_name)
        {
            return ExecDecision::Deny {
                reason: format!("tool '{}' is denied by policy", call.tool_name),
            };
        }

        if matches!(
            call.tool_name.as_str(),
            "run_command" | "start_background_command"
        ) && let Some(cmd) = call.arguments.get("command").and_then(|v| v.as_str())
            && let Some(reason) =
                match_denied_command(cmd, &self.workspace_rules.deny_command_prefixes)
        {
            return ExecDecision::Deny { reason };
        }

        if call.tool_name == "remove_file"
            && is_protected_remove_path(extract_write_path(&call.arguments))
        {
            return ExecDecision::Deny {
                reason: "remove_file cannot delete protected .git or .soma paths".to_string(),
            };
        }

        if is_mutating_file_tool(call)
            && let Some(path) = extract_write_path(&call.arguments)
            && let Some(glob) = self
                .workspace_rules
                .deny_write_globs
                .iter()
                .find(|pattern| glob_matches(pattern, path))
        {
            return ExecDecision::Deny {
                reason: format!("write path '{path}' is denied by workspace glob '{glob}'"),
            };
        }

        // 3. PlanOnly forbids all mutating calls.
        if mode == PermissionMode::PlanOnly && call.access_mode == ToolAccessMode::Mutating {
            return ExecDecision::Deny {
                reason: "session is in plan_only mode; mutating tools are forbidden".to_string(),
            };
        }

        // 4. Explicit allow rules (only reached if not denied and not blocked by PlanOnly).
        if self.allow_tools.contains(&call.tool_name)
            || self
                .workspace_rules
                .allow_tools
                .iter()
                .any(|t| t.trim() == call.tool_name)
        {
            return ExecDecision::Allow {
                reason: format!("tool '{}' is explicitly allowed", call.tool_name),
            };
        }

        if call.tool_name == "run_command"
            && !self.workspace_rules.allow_command_prefixes.is_empty()
            && call
                .arguments
                .get("command")
                .and_then(|v| v.as_str())
                .is_some_and(|cmd| {
                    is_safe_auto_command(cmd, &self.workspace_rules.allow_command_prefixes)
                })
        {
            return ExecDecision::Allow {
                reason: "command is explicitly allowed by workspace prefix rule".to_string(),
            };
        }

        if is_mutating_file_tool(call)
            && let Some(path) = extract_write_path(&call.arguments)
            && let Some(glob) = self
                .workspace_rules
                .allow_write_globs
                .iter()
                .find(|pattern| glob_matches(pattern, path))
        {
            return ExecDecision::Allow {
                reason: format!(
                    "write path '{path}' is explicitly allowed by workspace glob '{glob}'"
                ),
            };
        }

        // 5. Existing PermissionMode default rules.
        if call.access_mode == ToolAccessMode::ReadOnly {
            return ExecDecision::Allow {
                reason: "read-only tool allowed by default".to_string(),
            };
        }

        let prompt = |reason: &str| ExecDecision::PromptUser {
            reason: reason.to_string(),
            summary: format!("{}({})", call.tool_name, call.arguments),
        };
        if mode == PermissionMode::AskAll {
            return prompt("ask_all mode requires user confirmation for mutating tools");
        }
        if mode == PermissionMode::AutoEdit
            && matches!(
                call.tool_name.as_str(),
                "edit_file" | "write_file" | "multi_replace" | "remove_file"
            )
        {
            return ExecDecision::Allow {
                reason: "file edit auto-approved under auto_edit mode".to_string(),
            };
        }
        if !self.prompt_on_mutating {
            return ExecDecision::Allow {
                reason: "mutating tool allowed by policy".to_string(),
            };
        }
        if matches!(mode, PermissionMode::SafeAuto | PermissionMode::AutoEdit)
            && call.tool_name == "run_command"
            && call
                .arguments
                .get("command")
                .and_then(|v| v.as_str())
                .is_some_and(|cmd| is_safe_auto_command(cmd, &self.safe_command_prefixes))
        {
            return ExecDecision::Allow {
                reason: format!(
                    "safe read/test command auto-approved under {} mode",
                    mode.as_str()
                ),
            };
        }
        prompt("mutating tool requires user confirmation")
    }
}

#[derive(Debug, Clone)]
struct MockToolEntry {
    entry: ToolDirectoryEntry,
    schema: LoadedToolSchema,
}

/// Deterministic in-process mock provider implementing all 5 traits.
#[derive(Debug)]
pub struct MockOpsProvider {
    provider_name: String,
    protocol_version: ProtocolVersion,
    max_concurrency: usize,
    policy: RuleBasedExecutorPolicy,
    tools: RwLock<BTreeMap<String, MockToolEntry>>,
    store: RwLock<HashMap<String, String>>,
}

impl Default for MockOpsProvider {
    fn default() -> Self {
        Self::new("mock-ops")
    }
}

impl MockOpsProvider {
    /// Creates a deterministic in-process mock provider using [`ProtocolVersion::CURRENT`].
    #[must_use]
    pub fn new(provider_name: impl Into<String>) -> Self {
        Self {
            provider_name: provider_name.into(),
            protocol_version: ProtocolVersion::CURRENT,
            max_concurrency: 4,
            policy: RuleBasedExecutorPolicy::default(),
            tools: RwLock::new(BTreeMap::new()),
            store: RwLock::new(HashMap::new()),
        }
    }

    /// Overrides the advertised protocol version (useful for capability testing).
    #[must_use]
    pub fn with_protocol_version(mut self, protocol_version: ProtocolVersion) -> Self {
        self.protocol_version = protocol_version;
        self
    }

    /// Registers a mock tool. Rejects forbidden legacy names.
    pub fn register_tool(
        &self,
        schema: ToolSchema,
        tags: Vec<String>,
        _output_template: impl Into<String>,
    ) -> Result<(), OpsError> {
        let loaded = LoadedToolSchema::from_schema(schema.clone())?;
        let entry = ToolDirectoryEntry {
            name: schema.name.clone(),
            summary: schema.description,
            access_mode: schema.access_mode,
            tags,
        };
        self.tools.write().insert(
            entry.name.clone(),
            MockToolEntry {
                entry,
                schema: loaded,
            },
        );
        Ok(())
    }
}

impl ToolDirectory for MockOpsProvider {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Ok(self
            .tools
            .read()
            .values()
            .map(|t| t.entry.clone())
            .collect())
    }

    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let q = query.trim().to_ascii_lowercase();
        Ok(self
            .tools
            .read()
            .values()
            .filter(|t| {
                q.is_empty()
                    || t.entry.name.to_ascii_lowercase().contains(&q)
                    || t.entry.summary.to_ascii_lowercase().contains(&q)
                    || t.entry
                        .tags
                        .iter()
                        .any(|tag| tag.to_ascii_lowercase().contains(&q))
            })
            .map(|t| t.entry.clone())
            .collect())
    }
}

impl SchemaLoader for MockOpsProvider {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        let tools = self.tools.read();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            reject_legacy_ops_api(name)?;
            let item = tools
                .get(name)
                .ok_or_else(|| OpsError::UnknownTool(name.clone()))?;
            out.push(item.schema.clone());
        }
        Ok(out)
    }
}

impl ResultStore for MockOpsProvider {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError> {
        let sha256 = sha256_hex(payload.as_bytes());
        let id = format!("res_{}", &sha256[..16]);
        let byte_len = payload.len();
        self.store.write().insert(id.clone(), payload);
        Ok(ResultHandle {
            id,
            byte_len,
            sha256,
        })
    }

    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError> {
        let store = self.store.read();
        let payload = store
            .get(&handle.id)
            .ok_or_else(|| OpsError::ResultNotFound(handle.id.clone()))?;
        if offset >= payload.len() || limit == 0 {
            return Ok(String::new());
        }
        let start = floor_char_boundary(payload, offset);
        let end = floor_char_boundary(payload, offset.saturating_add(limit));
        Ok(payload[start..end].to_string())
    }

    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError> {
        self.read_range(handle, 0, max_bytes)
    }
}

impl CapabilityProbe for MockOpsProvider {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: self.provider_name.clone(),
            transport: OpsTransportKind::InProcessMock,
            protocol_version: self.protocol_version,
            supports_result_offload: true,
            max_concurrency: self.max_concurrency,
        })
    }
}

impl ExecutorPolicy for MockOpsProvider {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        self.policy.evaluate(call)
    }
}

/// Clean fallback provider used when external ops execution is disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct DisabledOpsProvider;

impl ToolDirectory for DisabledOpsProvider {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
    fn search_tools(&self, _query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl SchemaLoader for DisabledOpsProvider {
    fn load_schemas(&self, _names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl ResultStore for DisabledOpsProvider {
    fn put(&self, _payload: String) -> Result<ResultHandle, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
    fn read_range(
        &self,
        _handle: &ResultHandle,
        _offset: usize,
        _limit: usize,
    ) -> Result<String, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
    fn preview(&self, _handle: &ResultHandle, _max_bytes: usize) -> Result<String, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl CapabilityProbe for DisabledOpsProvider {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: "disabled".to_string(),
            transport: OpsTransportKind::Disabled,
            protocol_version: ProtocolVersion::CURRENT,
            supports_result_offload: false,
            max_concurrency: 0,
        })
    }
}

impl ExecutorPolicy for DisabledOpsProvider {
    fn evaluate(&self, _call: &ToolCallRequest) -> ExecDecision {
        ExecDecision::Deny {
            reason: OpsError::ProviderDisabled.to_string(),
        }
    }
}

/// Runtime registry supporting provider registration and live hot-swapping.
#[derive(Debug)]
pub struct OpsProviderRegistry {
    providers: RwLock<BTreeMap<String, Arc<dyn OpsProvider>>>,
    active: RwLock<String>,
}

impl Default for OpsProviderRegistry {
    fn default() -> Self {
        Self::new("disabled", Arc::new(DisabledOpsProvider))
    }
}

impl OpsProviderRegistry {
    /// Creates a registry initialized with a default active provider.
    #[must_use]
    pub fn new(default_name: impl Into<String>, provider: Arc<dyn OpsProvider>) -> Self {
        let name = default_name.into();
        let mut map = BTreeMap::new();
        map.insert(name.clone(), provider);
        Self {
            providers: RwLock::new(map),
            active: RwLock::new(name),
        }
    }

    /// Registers or replaces a named provider at runtime.
    pub fn register(&self, name: impl Into<String>, provider: Arc<dyn OpsProvider>) {
        self.providers.write().insert(name.into(), provider);
    }

    /// Hot-swaps the active provider by registered name, returning the previous active name.
    pub fn hot_swap(&self, name: &str) -> Result<String, OpsError> {
        if !self.providers.read().contains_key(name) {
            return Err(OpsError::UnknownTool(format!("ops provider '{name}'")));
        }
        let mut active = self.active.write();
        let prev = std::mem::replace(&mut *active, name.to_string());
        Ok(prev)
    }

    /// Returns the currently active provider handle.
    #[must_use]
    pub fn active(&self) -> Arc<dyn OpsProvider> {
        let name = self.active.read().clone();
        self.providers
            .read()
            .get(&name)
            .cloned()
            .unwrap_or_else(|| Arc::new(DisabledOpsProvider))
    }

    /// Returns the active provider's registered name.
    #[must_use]
    pub fn active_name(&self) -> String {
        self.active.read().clone()
    }

    /// Lists all registered provider names in deterministic order.
    #[must_use]
    pub fn list_providers(&self) -> Vec<String> {
        self.providers.read().keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_schema(name: &str, mode: ToolAccessMode) -> ToolSchema {
        ToolSchema {
            name: name.to_string(),
            description: format!("tool {name}"),
            access_mode: mode,
            input_schema: json!({"type": "object"}),
            idempotent: mode == ToolAccessMode::ReadOnly,
        }
    }

    #[test]
    fn legacy_api_and_jsonrpc_rejection() {
        for bad in [
            "FastCtx",
            "fast_ctx",
            "background",
            "ops_job_run",
            "OPS_JOB_1",
        ] {
            assert!(matches!(
                reject_legacy_ops_api(bad),
                Err(OpsError::LegacyApiForbidden(_))
            ));
            assert!(OpsJsonRpcRequest::new(json!(1), bad, json!({})).is_err());
        }
        assert!(
            OpsJsonRpcRequest::new(json!(2), "tools.call", json!({"tool_name": "FastCtx"}))
                .is_err()
        );
        assert!(
            OpsJsonRpcRequest::new(json!(3), "tools.call", json!({"tool_name": "read_file"}))
                .is_ok()
        );
    }

    #[test]
    fn mock_provider_directory_schema_offload_policy_and_caps() {
        let mock = MockOpsProvider::new("mock-a");
        mock.register_tool(
            sample_schema("read_file", ToolAccessMode::ReadOnly),
            vec!["fs".to_string()],
            "0123456789abcdefghij",
        )
        .unwrap();
        mock.register_tool(
            sample_schema("write_file", ToolAccessMode::Mutating),
            vec!["fs".to_string()],
            "written",
        )
        .unwrap();

        assert_eq!(mock.list_directory().unwrap().len(), 2);
        assert_eq!(mock.search_tools("read").unwrap().len(), 1);
        let schemas = mock.load_schemas(&["read_file".to_string()]).unwrap();
        assert_eq!(schemas[0].schema_sha256.len(), 64);

        let handle = mock.put("0123456789abcdefghij".to_string()).unwrap();
        assert_eq!(mock.preview(&handle, 5).unwrap(), "01234");
        assert_eq!(mock.read_range(&handle, 5, 5).unwrap(), "56789");

        let read_call = ToolCallRequest {
            call_id: "c1".to_string(),
            tool_name: "read_file".to_string(),
            arguments: json!({}),
            access_mode: ToolAccessMode::ReadOnly,
            timeout_ms: None,
        };
        let write_call = ToolCallRequest {
            call_id: "c2".to_string(),
            tool_name: "write_file".to_string(),
            arguments: json!({}),
            access_mode: ToolAccessMode::Mutating,
            timeout_ms: None,
        };
        assert!(matches!(
            mock.evaluate(&read_call),
            ExecDecision::Allow { .. }
        ));
        assert!(matches!(
            mock.evaluate(&write_call),
            ExecDecision::PromptUser { .. }
        ));

        let caps = mock.probe_capabilities().unwrap();
        assert_eq!(caps.provider_name, "mock-a");
        assert_eq!(caps.transport, OpsTransportKind::InProcessMock);
        assert_eq!(caps.protocol_version, ProtocolVersion::CURRENT);
        assert!(caps.supports_result_offload);

        let custom_ver =
            MockOpsProvider::new("custom-ver").with_protocol_version(ProtocolVersion::new(1, 3, 0));
        assert_eq!(
            custom_ver.probe_capabilities().unwrap().protocol_version,
            ProtocolVersion::new(1, 3, 0)
        );
    }

    #[test]
    fn registry_hot_swap_and_disabled_fallback() {
        let reg = OpsProviderRegistry::default();
        assert_eq!(reg.active_name(), "disabled");
        assert!(matches!(
            reg.active().list_directory(),
            Err(OpsError::ProviderDisabled)
        ));

        reg.register("mock", Arc::new(MockOpsProvider::new("mock")));
        assert_eq!(reg.hot_swap("mock").unwrap(), "disabled");
        assert_eq!(reg.active_name(), "mock");
        assert_eq!(
            reg.active().probe_capabilities().unwrap().transport,
            OpsTransportKind::InProcessMock
        );
        assert_eq!(reg.list_providers(), vec!["disabled", "mock"]);
    }
}
