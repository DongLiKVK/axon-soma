use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axon_ops_adapter::{
    CapabilityProbe, ExecutorPolicy, LoadedToolSchema, OpsCapabilities, OpsError, OpsTransportKind,
    PermissionMode, ResultHandle, ResultStore, RuleBasedExecutorPolicy, SchemaLoader,
    ToolDirectory, ToolDirectoryEntry, WorkspacePermissionRules, reject_legacy_ops_api,
};
use axon_protocol::{
    ExecDecision, ProtocolVersion, ToolAccessMode, ToolCallRequest, ToolSchema, sha256_hex,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::SomaError;
use crate::text_match::{
    CodeSymbol, GitIgnoreStack, ReplaceHunk, SimpleRegex, SymbolKind, apply_multi_replace,
    build_multi_hunk_unified_diff, detect_symbol_language, extract_symbols,
    format_edited_context_preview, format_symbol_outline, glob_matches, parse_symbol_kind,
    score_search_match,
};

/// Default inline byte budget for `read_file` (24 KiB, line-boundary truncated).
pub const READ_FILE_INLINE_BUDGET: usize = 24_576;
/// Default inline byte budget for `run_command`, `search_text`, and `glob_files` (8 KiB).
pub const COMMAND_SEARCH_INLINE_BUDGET: usize = 8_192;
/// Default inline byte budget for all other tools (4 KiB).
pub const DEFAULT_TOOL_INLINE_BUDGET: usize = 4_096;
/// Maximum byte length of compact edited-context echo appended to `edit_file` output.
const EDIT_CONTEXT_ECHO_MAX_BYTES: usize = 1_536;
const EDIT_CONTEXT_ECHO_LINES: usize = 3;

/// Returns the tiered inline byte budget for `tool_name`.
#[must_use]
pub fn inline_budget_for_tool(tool_name: &str) -> usize {
    match tool_name {
        "read_file" => READ_FILE_INLINE_BUDGET,
        "run_command" | "search_text" | "glob_files" => COMMAND_SEARCH_INLINE_BUDGET,
        _ => DEFAULT_TOOL_INLINE_BUDGET,
    }
}

/// Truncates `text` strictly on a `\n` line boundary (unless line 1 alone exceeds `max_bytes`),
/// appending a compact offload reference within `max_bytes`.
#[must_use]
pub fn truncate_on_line_boundary(text: &str, max_bytes: usize, handle_id: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = format!(
        "\n... [truncated at line boundary; full output ({} bytes) in {handle_id}]",
        text.len()
    );
    if max_bytes <= marker.len() {
        let end = floor_char_boundary(text, max_bytes);
        return text[..end].to_string();
    }
    let avail = max_bytes - marker.len();
    let candidate_end = floor_char_boundary(text, avail);
    let prefix = &text[..candidate_end];
    // First line alone exceeded `avail`: fall back to UTF-8 char boundary.
    let cut = prefix.rfind('\n').unwrap_or(candidate_end);
    let mut out = String::with_capacity(cut + marker.len());
    out.push_str(&text[..cut]);
    out.push_str(&marker);
    out
}

/// Head + Tail truncation retaining ~35% head and ~65% tail (preserving compiler/test errors at tail).
#[must_use]
pub fn truncate_head_tail(text: &str, max_bytes: usize, handle_id: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let total_bytes = text.len();
    let total_lines = text.lines().count();
    let marker_template = |lines: usize, bytes: usize| {
        format!("\n... [omitted {lines} lines / {bytes} bytes; full output in {handle_id}] ...\n")
    };
    let worst_marker = marker_template(total_lines, total_bytes);
    if max_bytes <= worst_marker.len() + 32 {
        return truncate_on_line_boundary(text, max_bytes, handle_id);
    }
    let content_budget = max_bytes - worst_marker.len();
    let head_target = (content_budget * 35) / 100;
    let tail_target = content_budget - head_target;

    let head_raw_end = floor_char_boundary(text, head_target);
    let head_end = text[..head_raw_end]
        .rfind('\n')
        .filter(|&pos| pos > 0)
        .unwrap_or(head_raw_end);

    let mut tail_raw_start = text.len().saturating_sub(tail_target);
    while tail_raw_start < text.len() && !text.is_char_boundary(tail_raw_start) {
        tail_raw_start += 1;
    }
    let tail_start = text[tail_raw_start..]
        .find('\n')
        .map(|off| tail_raw_start + off + 1)
        .filter(|&pos| pos < text.len() && pos >= head_end)
        .unwrap_or_else(|| tail_raw_start.max(head_end));

    let omitted = &text[head_end..tail_start];
    let omitted_bytes = omitted.len();
    let omitted_lines = omitted.lines().count();
    let marker = marker_template(omitted_lines, omitted_bytes);
    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    if out.len() > max_bytes {
        return truncate_on_line_boundary(text, max_bytes, handle_id);
    }
    out
}

const DEFAULT_MAX_LIST_ENTRIES: usize = 200;
const DEFAULT_READ_FILE_MAX_LINES: usize = 600;
const MAX_READ_FILE_LINES: usize = 1000;
const MAX_READ_FILE_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_SEARCH_MATCHES: usize = 100;
const DEFAULT_MAX_MATCHES_PER_FILE: usize = 20;
const MAX_SEARCH_MATCHES_LIMIT: usize = 500;
const MAX_SEARCH_CANDIDATES: usize = 10_000;
const MAX_SEARCH_FILES: usize = 20_000;
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_MAX_SYMBOLS: usize = 200;
const MAX_SYMBOLS_LIMIT: usize = 1_000;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
pub const DEFAULT_CMD_TIMEOUT_MS: u64 = 30_000;
const MIN_CMD_TIMEOUT_MS: u64 = 100;
pub const MAX_CMD_TIMEOUT_MS: u64 = 120_000;
const TURN_DEADLINE_SAFETY_BUFFER_MS: u64 = 5_000;
const TURN_DEADLINE_MIN_CLAMP_MS: u64 = 2_000;
const MAX_CMD_STREAM_BYTES: usize = 256 * 1024;
const CMD_POLL_INTERVAL_MS: u64 = 15;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// Computes effective `run_command` timeout in ms, optionally clamped by the enclosing turn deadline.
#[must_use]
pub fn effective_command_timeout_ms(
    requested_ms: Option<u64>,
    turn_deadline: Option<Instant>,
    now: Instant,
) -> u64 {
    let base = requested_ms
        .unwrap_or(DEFAULT_CMD_TIMEOUT_MS)
        .clamp(MIN_CMD_TIMEOUT_MS, MAX_CMD_TIMEOUT_MS);
    match turn_deadline {
        Some(deadline) => {
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            let budget_cap = remaining_ms
                .saturating_sub(TURN_DEADLINE_SAFETY_BUFFER_MS)
                .max(TURN_DEADLINE_MIN_CLAMP_MS);
            base.min(budget_cap)
        }
        None => base,
    }
}

/// Streaming output callback receiving `(stream_name, chunk)` from `run_command`.
pub type CommandChunkFn = dyn Fn(&str, &str) + Send + Sync;

/// Structured result of executing one approved workspace tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecutionOutput {
    pub ok: bool,
    pub output_preview: String,
    pub offloaded_handle: Option<ResultHandle>,
    pub unified_diff: Option<String>,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub sandbox_probe: Option<crate::sandbox::SandboxProbeReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitStatus {
    pub workspace_root: String,
    pub branch: String,
    pub head_sha: String,
    pub clean: bool,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub diff_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyWorktreeRequest {
    pub worktree_path: String,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommitRequest {
    pub message: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrDraftRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceActionResponse {
    pub status: String,
    pub confirmed: bool,
    pub message: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrDraftResponse {
    pub title: String,
    pub base_branch: String,
    pub head_branch: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub diff_stat: String,
    pub body_markdown: String,
    pub push_executed: bool,
    pub notice: String,
}

/// Sandboxed, policy-gated local workspace implementation of all 6 `axon-ops-adapter` traits.
#[derive(Debug)]
pub struct LocalWorkspaceOps {
    workspace_root: RwLock<PathBuf>,
    policy: RwLock<RuleBasedExecutorPolicy>,
    tools: BTreeMap<String, LoadedToolSchema>,
    directory: Vec<ToolDirectoryEntry>,
    store: RwLock<HashMap<String, String>>,
    sandbox_profile: RwLock<crate::sandbox::SandboxProfile>,
    sandbox_fail_closed: RwLock<bool>,
    managed_sandbox: RwLock<crate::sandbox::ManagedSandboxConfig>,
}

impl LocalWorkspaceOps {
    /// Opens a sandboxed ops provider rooted at `workspace_root`.
    pub fn new(workspace_root: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&workspace_root).map_err(|err| SomaError::Io(err.to_string()))?;
        let canonical = fs::canonicalize(&workspace_root)
            .map_err(|err| SomaError::Io(format!("canonicalize workspace root: {err}")))?;
        let (tools, directory) = build_builtin_tools();
        Ok(Self {
            workspace_root: RwLock::new(canonical),
            policy: RwLock::new(RuleBasedExecutorPolicy::default()),
            tools,
            directory,
            store: RwLock::new(HashMap::new()),
            sandbox_profile: RwLock::new(crate::sandbox::SandboxProfile::default()),
            sandbox_fail_closed: RwLock::new(true),
            managed_sandbox: RwLock::new(crate::sandbox::ManagedSandboxConfig::from_env()),
        })
    }

    /// Configures active sandbox profile, fail-closed policy, and managed kernel backend settings.
    pub fn configure_sandbox(
        &self,
        profile: crate::sandbox::SandboxProfile,
        fail_closed: bool,
        managed: crate::sandbox::ManagedSandboxConfig,
    ) {
        *self.sandbox_profile.write() = profile;
        *self.sandbox_fail_closed.write() = fail_closed;
        *self.managed_sandbox.write() = managed;
    }

    /// Returns the currently configured sandbox profile.
    #[must_use]
    pub fn sandbox_profile(&self) -> crate::sandbox::SandboxProfile {
        *self.sandbox_profile.read()
    }

    /// Returns whether fail-closed kernel enforcement is enabled.
    #[must_use]
    pub fn sandbox_fail_closed(&self) -> bool {
        *self.sandbox_fail_closed.read()
    }

    /// Returns a clone of the active managed sandbox configuration.
    #[must_use]
    pub fn managed_sandbox_config(&self) -> crate::sandbox::ManagedSandboxConfig {
        self.managed_sandbox.read().clone()
    }

    /// Replaces the active workspace permission rules on the policy evaluator.
    pub fn apply_workspace_rules(&self, rules: WorkspacePermissionRules) {
        self.policy.write().apply_workspace_rules(rules);
    }

    /// Returns a clone of the active workspace permission rules.
    #[must_use]
    pub fn workspace_rules(&self) -> WorkspacePermissionRules {
        self.policy.read().workspace_rules().clone()
    }

    /// Re-validates tool arguments against workspace path containment and sandbox Fail-Closed
    /// requirements (used after `PreToolUse` hooks rewrite arguments via `updated_arguments`).
    pub fn precheck_tool_arguments(&self, call: &ToolCallRequest) -> Result<(), SomaError> {
        let root = self.workspace_root();
        match call.tool_name.as_str() {
            "read_file" => {
                if let Some(rel) = call
                    .arguments
                    .get("path")
                    .or_else(|| call.arguments.get("file_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    resolve_safe_path(&root, rel, false)?;
                }
                if let Some(arr) = call.arguments.get("paths").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(rel) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            resolve_safe_path(&root, rel, true)?;
                        }
                    }
                }
            }
            "list_symbols" | "edit_file" | "write_file" | "remove_file" => {
                if let Some(rel) = call
                    .arguments
                    .get("path")
                    .or_else(|| call.arguments.get("file_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let allow_missing = matches!(call.tool_name.as_str(), "write_file");
                    resolve_safe_path(&root, rel, allow_missing)?;
                }
            }
            "multi_replace" => {
                for rel in extract_multi_replace_paths(&call.arguments) {
                    resolve_safe_path(&root, &rel, false)?;
                }
            }
            "list_files" | "glob_files" | "search_text" => {
                if let Some(rel) = call
                    .arguments
                    .get("path")
                    .or_else(|| call.arguments.get("dir"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    resolve_safe_path(&root, rel, false)?;
                }
            }
            "run_command" | "start_background_command" => {
                let cmd = call
                    .arguments
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if cmd.is_empty() {
                    return Err(SomaError::InvalidRequest(
                        "command argument must not be empty after hook rewrite".to_string(),
                    ));
                }
                let profile = self.sandbox_profile();
                let managed = self.managed_sandbox_config();
                let (probe, _) = crate::sandbox::probe_sandbox_with_config(profile, &managed);
                crate::sandbox::enforce_fail_closed(profile, &probe, self.sandbox_fail_closed())?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Returns the canonical active workspace root path.
    #[must_use]
    pub fn workspace_root(&self) -> PathBuf {
        self.workspace_root.read().clone()
    }

    /// Changes the active sandboxed workspace root after verifying it exists and is a directory.
    pub fn set_workspace_root(&self, new_root: PathBuf) -> Result<PathBuf, SomaError> {
        if !new_root.is_dir() {
            return Err(SomaError::InvalidRequest(format!(
                "workspace root does not exist or is not a directory: {}",
                new_root.display()
            )));
        }
        let canonical = fs::canonicalize(&new_root)
            .map_err(|err| SomaError::Io(format!("canonicalize workspace root: {err}")))?;
        *self.workspace_root.write() = canonical.clone();
        Ok(canonical)
    }

    /// Returns the authoritative [`ToolAccessMode`] for a built-in tool, rejecting unknown/legacy names.
    pub fn lookup_access_mode(&self, tool_name: &str) -> Result<ToolAccessMode, SomaError> {
        reject_legacy_ops_api(tool_name)
            .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
        self.tools
            .get(tool_name)
            .map(|loaded| loaded.schema.access_mode)
            .ok_or_else(|| {
                SomaError::InvalidRequest(format!("unknown workspace tool: {tool_name}"))
            })
    }

    /// Returns schemas for all built-in tools (used for live LLM tool calling).
    #[must_use]
    pub fn all_schemas(&self) -> Vec<ToolSchema> {
        self.tools.values().map(|t| t.schema.clone()).collect()
    }

    /// Evaluates a tool call under the given session permission mode.
    #[must_use]
    pub fn evaluate_with_mode(&self, call: &ToolCallRequest, mode: PermissionMode) -> ExecDecision {
        self.evaluate_policy_internal(call, Some(mode))
    }

    fn evaluate_policy_internal(
        &self,
        call: &ToolCallRequest,
        mode: Option<PermissionMode>,
    ) -> ExecDecision {
        let root = self.workspace_root();
        let policy = self.policy.read();
        if call.tool_name != "multi_replace" {
            let normalized_call;
            let call_ref = if matches!(
                call.tool_name.as_str(),
                "edit_file" | "write_file" | "remove_file"
            ) && let Some(obj) = call.arguments.as_object()
            {
                let mut cloned_obj = obj.clone();
                let mut changed = false;
                for key in ["path", "file_path"] {
                    if let Some(raw) = cloned_obj.get(key).and_then(Value::as_str) {
                        let norm = normalize_workspace_rel_for_policy(&root, raw);
                        if norm != raw {
                            cloned_obj.insert(key.to_string(), Value::String(norm));
                            changed = true;
                        }
                    }
                }
                if changed {
                    normalized_call = ToolCallRequest {
                        call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        arguments: Value::Object(cloned_obj),
                        access_mode: call.access_mode,
                        timeout_ms: call.timeout_ms,
                    };
                    &normalized_call
                } else {
                    call
                }
            } else {
                call
            };
            return match mode {
                Some(m) => policy.evaluate_with_mode(call_ref, m),
                None => policy.evaluate(call_ref),
            };
        }

        if let Err(err) = reject_legacy_ops_api(&call.tool_name) {
            return ExecDecision::Deny {
                reason: err.to_string(),
            };
        }

        let probe_no_path = ToolCallRequest {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments: Value::Object(serde_json::Map::new()),
            access_mode: call.access_mode,
            timeout_ms: call.timeout_ms,
        };
        let base_decision = match mode {
            Some(m) => policy.evaluate_with_mode(&probe_no_path, m),
            None => policy.evaluate(&probe_no_path),
        };
        if matches!(base_decision, ExecDecision::Deny { .. }) {
            return base_decision;
        }

        let rules = policy.workspace_rules();
        let target_paths: Vec<String> = extract_multi_replace_paths(&call.arguments)
            .into_iter()
            .map(|p| normalize_workspace_rel_for_policy(&root, &p))
            .collect();
        for path in &target_paths {
            if let Some(glob) = rules
                .deny_write_globs
                .iter()
                .find(|pattern| glob_matches(pattern, path))
            {
                return ExecDecision::Deny {
                    reason: format!("write path '{path}' is denied by workspace glob '{glob}'"),
                };
            }
        }

        if rules.allow_tools.iter().any(|t| t.trim() == call.tool_name) {
            return ExecDecision::Allow {
                reason: format!("tool '{}' is explicitly allowed", call.tool_name),
            };
        }

        if !target_paths.is_empty()
            && !rules.allow_write_globs.is_empty()
            && target_paths.iter().all(|path| {
                rules
                    .allow_write_globs
                    .iter()
                    .any(|pattern| glob_matches(pattern, path))
            })
        {
            return ExecDecision::Allow {
                reason: "all multi_replace paths are explicitly allowed by workspace globs"
                    .to_string(),
            };
        }

        if mode == Some(PermissionMode::AutoEdit) && call.access_mode == ToolAccessMode::Mutating {
            return ExecDecision::Allow {
                reason: "file edit auto-approved under auto_edit mode".to_string(),
            };
        }

        base_decision
    }

    /// Extracts code symbols from a single workspace file.
    pub fn index_file_symbols(&self, rel_path: &str) -> Result<Vec<CodeSymbol>, SomaError> {
        let root = self.workspace_root();
        let target = resolve_safe_path(&root, rel_path, false)?;
        if !target.is_file() {
            return Err(SomaError::InvalidRequest(format!(
                "symbol index target is not a file: {rel_path}"
            )));
        }
        let content = fs::read_to_string(&target)
            .map_err(|err| SomaError::Io(format!("read '{rel_path}' failed: {err}")))?;
        Ok(extract_symbols(rel_path, &content))
    }

    /// Queries code symbols inside a workspace file or directory with optional name/kind filters.
    pub fn query_symbols(
        &self,
        rel_path: &str,
        query: Option<&str>,
        kind: Option<SymbolKind>,
        max_symbols: usize,
    ) -> Result<Vec<(String, CodeSymbol)>, SomaError> {
        let root = self.workspace_root();
        let cap = max_symbols.clamp(1, MAX_SYMBOLS_LIMIT);
        let (items, _) =
            collect_symbols_in_path(&root, rel_path, query, kind, None, None, true, cap)?;
        Ok(items)
    }

    /// Computes a human-reviewable preview (unified diff or command block) prior to execution.
    pub fn preview_call(&self, call: &ToolCallRequest) -> Result<Option<String>, SomaError> {
        let root = self.workspace_root();
        match call.tool_name.as_str() {
            "edit_file" => {
                let prepared = prepare_edit_file(&root, &call.arguments)?;
                Ok(Some(build_multi_hunk_unified_diff(
                    &prepared.rel,
                    &prepared.old_text,
                    &prepared.new_text,
                    3,
                )))
            }
            "multi_replace" => {
                let prepared = prepare_multi_replace(&root, &call.arguments)?;
                let diffs: Vec<String> = prepared
                    .iter()
                    .map(|p| build_multi_hunk_unified_diff(&p.rel, &p.old_text, &p.new_text, 3))
                    .filter(|d| !d.is_empty())
                    .collect();
                Ok(Some(diffs.join("\n")))
            }
            "write_file" => {
                let rel = require_string_arg(&call.arguments, "path")?;
                let content = require_string_arg(&call.arguments, "content")?;
                let target = resolve_safe_path(&root, &rel, true)?;
                let old_text = if target.is_file() {
                    fs::read_to_string(&target).unwrap_or_default()
                } else {
                    String::new()
                };
                Ok(Some(build_unified_diff(&rel, &old_text, &content)))
            }
            "run_command" => {
                let cmd = require_string_arg(&call.arguments, "command")?;
                Ok(Some(format!(
                    "--- cwd: {}\n+++ command\n@@ exec @@\n+{cmd}",
                    root.display()
                )))
            }
            _ => Ok(None),
        }
    }

    /// Executes a single validated/approved tool call with bounded inline preview and offload store.
    pub fn execute_single_approved(
        &self,
        call: &ToolCallRequest,
        inline_byte_budget: usize,
    ) -> Result<ToolExecutionOutput, SomaError> {
        self.execute_single_approved_with_hooks(call, inline_byte_budget, None, None)
    }

    /// Executes a single validated/approved tool call with optional cancellation and streaming chunk hooks.
    pub fn execute_single_approved_with_hooks(
        &self,
        call: &ToolCallRequest,
        inline_byte_budget: usize,
        cancel: Option<&axon_gateway::CancelToken>,
        on_chunk: Option<&CommandChunkFn>,
    ) -> Result<ToolExecutionOutput, SomaError> {
        self.execute_single_approved_with_options(call, inline_byte_budget, cancel, on_chunk, None)
    }

    /// Executes a single validated/approved tool call with optional cancellation, streaming chunk
    /// hooks, and enclosing turn deadline for dynamic `run_command` timeout clamping.
    pub fn execute_single_approved_with_options(
        &self,
        call: &ToolCallRequest,
        inline_byte_budget: usize,
        cancel: Option<&axon_gateway::CancelToken>,
        on_chunk: Option<&CommandChunkFn>,
        turn_deadline: Option<Instant>,
    ) -> Result<ToolExecutionOutput, SomaError> {
        reject_legacy_ops_api(&call.tool_name)
            .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
        let started = Instant::now();
        let root = self.workspace_root();

        let (ok, raw_output, unified_diff, error, sandbox_probe) = match call.tool_name.as_str() {
            "list_files" => match exec_list_files(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "read_file" => match exec_read_file(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "search_text" => match exec_search_text(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "glob_files" => match exec_glob_files(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "git_status" => match self.exec_git_status() {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "git_diff" => match self.exec_git_diff(&call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "list_symbols" => match exec_list_symbols(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "edit_file" => match exec_edit_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "multi_replace" => match exec_multi_replace(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "write_file" => match exec_write_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "remove_file" => match exec_remove_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "run_command" => {
                let profile = self.sandbox_profile();
                let fail_closed = self.sandbox_fail_closed();
                let managed = self.managed_sandbox_config();
                match exec_run_command(
                    &root,
                    &call.arguments,
                    profile,
                    fail_closed,
                    &managed,
                    cancel,
                    on_chunk,
                    turn_deadline,
                ) {
                    Ok((cmd_ok, text, cmd_err, probe)) => {
                        (cmd_ok, text, None, cmd_err, Some(probe))
                    }
                    Err(err) => (false, String::new(), None, Some(err.to_string()), None),
                }
            }
            name @ ("delegate_subagent"
            | "subagent_status"
            | "wait_subagent"
            | "review_subagent_diff"
            | "load_skill"
            | "web_fetch"
            | "start_background_command"
            | "background_command_status"
            | "stop_background_command"
            | "todo_write"
            | "ask_user"
            | "lsp_diagnostics"
            | "lsp_definition"
            | "lsp_references"
            | "enter_plan_mode"
            | "submit_plan"
            | "plan_validate_dag"
            | "race_worktree_candidates"
            | "invoke_tool") => (
                false,
                String::new(),
                None,
                Some(format!("{name} is handled by SessionBridge")),
                None,
            ),
            other => (
                false,
                String::new(),
                None,
                Some(format!("unknown workspace tool: {other}")),
                None,
            ),
        };

        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let budget = if inline_byte_budget == 0 {
            inline_budget_for_tool(&call.tool_name)
        } else {
            inline_byte_budget
        };

        let (output_preview, offloaded_handle) = if raw_output.len() > budget {
            let handle = self
                .put(raw_output.clone())
                .map_err(|err| SomaError::Io(err.to_string()))?;
            let preview = match call.tool_name.as_str() {
                "run_command" => truncate_head_tail(&raw_output, budget, &handle.id),
                "read_file" | "search_text" | "glob_files" => {
                    truncate_on_line_boundary(&raw_output, budget, &handle.id)
                }
                _ => self
                    .preview(&handle, budget)
                    .map_err(|err| SomaError::Io(err.to_string()))?,
            };
            (preview, Some(handle))
        } else {
            (raw_output, None)
        };

        Ok(ToolExecutionOutput {
            ok,
            output_preview,
            offloaded_handle,
            unified_diff,
            error,
            duration_ms,
            sandbox_probe,
        })
    }
}

fn workspace_git(root: &Path, args: &[&str]) -> Result<String, SomaError> {
    let output = Command::new("git")
        .current_dir(root)
        // Avoid index refresh writes on review and treat file arguments literally.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(args)
        .output()
        .map_err(|err| SomaError::Io(format!("run git: {err}")))?;
    if !output.status.success() {
        return Err(SomaError::Io(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn current_branch(root: &Path) -> Result<String, SomaError> {
    // An unborn branch has a symbolic HEAD but no commit to resolve.
    workspace_git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .or_else(|_| workspace_git(root, &["symbolic-ref", "--short", "HEAD"]))
        .map(|branch| branch.trim().to_owned())
}

fn changed_paths(root: &Path) -> Result<Vec<String>, SomaError> {
    let status = workspace_git(root, &["status", "--porcelain", "-z", "-uall"])?;
    let mut entries = status.split_terminator('\0');
    let mut paths = Vec::new();
    while let Some(entry) = entries.next() {
        if let Some(path) = entry.get(3..) {
            paths.push(path.to_owned());
            // With -z the old rename/copy path follows the destination.
            if entry[..2].contains(['R', 'C']) {
                entries.next();
            }
        }
    }
    Ok(paths)
}

fn action_path(root: &Path, rel: &str) -> Result<PathBuf, SomaError> {
    if rel.trim() != rel
        || rel.starts_with('\\')
        || rel.contains(['\0', ':'])
        || rel
            .split(['/', '\\'])
            .any(|part| part == ".." || part.eq_ignore_ascii_case(".git"))
        || Path::new(rel).file_name().is_none()
    {
        return Err(SomaError::InvalidRequest(format!(
            "unsafe file path: {rel}"
        )));
    }
    let resolved = resolve_safe_path(root, rel, true)?;
    // Do not redirect an owned file to another file, even via a dangling link.
    if root
        .join(rel)
        .ancestors()
        .take_while(|p| *p != root)
        .any(Path::is_symlink)
    {
        return Err(SomaError::InvalidRequest(format!(
            "symlink in file path: {rel}"
        )));
    }
    Ok(resolved)
}

impl LocalWorkspaceOps {
    pub fn git_review_diff(&self) -> Result<WorkspaceGitStatus, SomaError> {
        let root = self.workspace_root();
        let changed_files = changed_paths(&root)?;
        Ok(WorkspaceGitStatus {
            workspace_root: root.display().to_string(),
            branch: current_branch(&root)?,
            head_sha: workspace_git(&root, &["rev-parse", "--short", "HEAD"])
                .unwrap_or_default()
                .trim()
                .to_owned(),
            clean: changed_files.is_empty(),
            changed_files,
            diff_text: workspace_git(&root, &["diff"])?,
        })
    }

    pub fn apply_worktree_files(
        &self,
        req: &ApplyWorktreeRequest,
    ) -> Result<WorkspaceActionResponse, SomaError> {
        let root = self.workspace_root();
        let source = Path::new(&req.worktree_path);
        if !source.is_dir() || !(1..=32).contains(&req.owned_files.len()) {
            return Err(SomaError::InvalidRequest(
                "expected a worktree directory and 1..=32 owned files".into(),
            ));
        }
        let source = source
            .canonicalize()
            .map_err(|e| SomaError::Io(e.to_string()))?;
        let mut copies = Vec::new();
        let mut diffs = Vec::new();
        for rel in &req.owned_files {
            let from = action_path(&source, rel)?;
            let to = action_path(&root, rel)?;
            if !from.is_file() {
                continue;
            }
            let old = match fs::read(&to) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(SomaError::Io(e.to_string())),
            };
            let new = fs::read(&from).map_err(|e| SomaError::Io(e.to_string()))?;
            diffs.push(build_unified_diff(
                rel,
                &String::from_utf8_lossy(&old),
                &String::from_utf8_lossy(&new),
            ));
            copies.push((rel.clone(), to, new));
        }
        // Validate the entire batch before creating even the first directory.
        let mut files = Vec::new();
        for (rel, to, bytes) in copies {
            if req.confirmed {
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent).map_err(|e| SomaError::Io(e.to_string()))?;
                }
                fs::write(to, bytes).map_err(|e| SomaError::Io(e.to_string()))?;
            }
            files.push(rel);
        }
        let (status, message) = if req.confirmed {
            ("applied", "Applied worktree files.")
        } else {
            ("preview", "Worktree preview; no files written.")
        };
        Ok(WorkspaceActionResponse {
            status: status.into(),
            confirmed: req.confirmed,
            message: message.into(),
            files,
            diff_preview: Some(diffs.join("\n")),
            commit_sha: None,
        })
    }

    pub fn git_commit_confirmed(
        &self,
        req: &GitCommitRequest,
    ) -> Result<WorkspaceActionResponse, SomaError> {
        if req.message.trim().is_empty() || req.message.contains('\0') {
            return Err(SomaError::InvalidRequest("invalid commit message".into()));
        }
        let root = self.workspace_root();
        for file in &req.files {
            action_path(&root, file)?;
        }
        let mut response = WorkspaceActionResponse {
            status: "preview".into(),
            confirmed: req.confirmed,
            message: req.message.clone(),
            files: req.files.clone(),
            diff_preview: None,
            commit_sha: None,
        };
        if !req.confirmed {
            response.diff_preview = Some(workspace_git(&root, &["status", "--porcelain"])?);
            return Ok(response);
        }
        if req.files.is_empty() {
            workspace_git(&root, &["add", "-A"])?;
        } else {
            let mut args = vec!["add", "--"];
            args.extend(req.files.iter().map(String::as_str));
            workspace_git(&root, &args)?;
        }
        workspace_git(&root, &["commit", "-m", &req.message])?;
        let sha = workspace_git(&root, &["rev-parse", "--short", "HEAD"])?;
        response.status = "committed".into();
        response.commit_sha = Some(sha.trim().to_owned());
        Ok(response)
    }

    pub fn build_pr_draft(&self, req: &PrDraftRequest) -> Result<PrDraftResponse, SomaError> {
        let root = self.workspace_root();
        let head_branch = current_branch(&root)?;
        let base_branch = req.base_branch.as_deref().unwrap_or("main").to_owned();
        let mut changed_files = changed_paths(&root)?;
        let mut diff_stat = workspace_git(&root, &["diff", "--stat"])?;
        if changed_files.is_empty() {
            let range = format!("{base_branch}..HEAD");
            if let Ok(names) = workspace_git(
                &root,
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    "--end-of-options",
                    &range,
                    "--",
                ],
            ) {
                changed_files = names.split_terminator('\0').map(str::to_owned).collect();
                diff_stat =
                    workspace_git(&root, &["diff", "--stat", "--end-of-options", &range, "--"])?;
            }
        }
        let title = req
            .title
            .clone()
            .unwrap_or_else(|| format!("Merge {head_branch} into {base_branch}"));
        let mut body_markdown = format!("## Summary\n\n{title}\n\n## Changes\n\n");
        for path in &changed_files {
            body_markdown.push_str(&format!("- `{path}`\n"));
        }
        body_markdown.push_str("\n## Verification\n\n- [ ] Run tests and review the diff.\n");
        Ok(PrDraftResponse {
            title,
            base_branch,
            head_branch,
            changed_files,
            diff_stat,
            body_markdown,
            push_executed: false,
            notice: "Draft generated locally; no git push was executed.".into(),
        })
    }

    fn exec_git_status(&self) -> Result<String, SomaError> {
        let status = self.git_review_diff()?;
        let mut out = format!(
            "branch: {}\nhead: {}\nclean: {}",
            status.branch,
            if status.head_sha.is_empty() {
                "(unborn)"
            } else {
                &status.head_sha
            },
            status.clean
        );
        if !status.changed_files.is_empty() {
            out.push_str("\nchanged_files:\n");
            for file in &status.changed_files {
                out.push_str(&format!("- {file}\n"));
            }
        }
        Ok(out.trim_end().to_string())
    }

    fn exec_git_diff(&self, args: &Value) -> Result<String, SomaError> {
        let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .map_or(32 * 1024, |n| (n as usize).clamp(256, 128 * 1024));
        let path_filter = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let diff_text = if !staged && path_filter.is_none() {
            self.git_review_diff()?.diff_text
        } else {
            let root = self.workspace_root();
            let mut git_args = vec!["diff"];
            if staged {
                git_args.push("--cached");
            }
            if let Some(rel) = path_filter {
                let _ = resolve_safe_path(&root, rel, true)?;
                git_args.push("--");
                git_args.push(rel);
            }
            workspace_git(&root, &git_args)?
        };

        if diff_text.trim().is_empty() {
            return Ok("(no diff)".to_string());
        }
        if diff_text.len() > max_bytes {
            let end = floor_char_boundary(&diff_text, max_bytes);
            Ok(format!(
                "{}\n... [diff truncated at {max_bytes} bytes]",
                &diff_text[..end]
            ))
        } else {
            Ok(diff_text.trim_end().to_string())
        }
    }
}

impl ToolDirectory for LocalWorkspaceOps {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Ok(self.directory.clone())
    }

    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let tokens = tokenize_tool_query(query);
        if tokens.is_empty() {
            return Ok(self.directory.clone());
        }
        let mut scored: Vec<(u32, ToolDirectoryEntry)> = self
            .directory
            .iter()
            .filter_map(|entry| {
                let score = score_tool_directory_entry(entry, &tokens);
                (score > 0).then(|| (score, entry.clone()))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        Ok(scored.into_iter().map(|(_, entry)| entry).collect())
    }
}

impl SchemaLoader for LocalWorkspaceOps {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        let mut out = Vec::new();
        for name in names {
            reject_legacy_ops_api(name)?;
            if let Some(loaded) = self.tools.get(name) {
                out.push(loaded.clone());
            } else {
                return Err(OpsError::UnknownTool(name.clone()));
            }
        }
        Ok(out)
    }
}

impl ExecutorPolicy for LocalWorkspaceOps {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        self.evaluate_policy_internal(call, None)
    }
}

impl ResultStore for LocalWorkspaceOps {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError> {
        let sha = sha256_hex(payload.as_bytes());
        let id = format!("res_{}", sha.get(..16).unwrap_or(&sha));
        let byte_len = payload.len();
        self.store.write().insert(id.clone(), payload);
        Ok(ResultHandle {
            id,
            byte_len,
            sha256: sha,
        })
    }

    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError> {
        let guard = self.store.read();
        let data = guard
            .get(&handle.id)
            .ok_or_else(|| OpsError::ResultNotFound(handle.id.clone()))?;
        let start = floor_char_boundary(data, offset);
        let end = floor_char_boundary(data, start.saturating_add(limit));
        Ok(data[start..end].to_string())
    }

    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError> {
        let guard = self.store.read();
        let data = guard
            .get(&handle.id)
            .ok_or_else(|| OpsError::ResultNotFound(handle.id.clone()))?;
        let end = floor_char_boundary(data, max_bytes);
        Ok(data[..end].to_string())
    }
}

impl CapabilityProbe for LocalWorkspaceOps {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: "local-workspace-ops".to_string(),
            transport: OpsTransportKind::LocalWorkspace,
            protocol_version: ProtocolVersion::CURRENT,
            supports_result_offload: true,
            max_concurrency: 1,
        })
    }
}

/// Resolves a relative or workspace-internal absolute path strictly inside `root`, rejecting
/// escapes, traversal, ADS, DOS device names, UNC/device paths, and symlink/junction escapes.
pub fn resolve_safe_path(
    root: &Path,
    rel: &str,
    allow_missing: bool,
) -> Result<PathBuf, SomaError> {
    if rel.contains('\0') {
        return Err(SomaError::InvalidRequest(
            "path contains NUL byte".to_string(),
        ));
    }
    let normalized = rel.trim();
    match crate::sandbox::validate_workspace_path(root, Path::new(normalized), allow_missing) {
        Ok(path) => Ok(path),
        Err(violation) => match violation.kind {
            crate::sandbox::SandboxViolationKind::AbsolutePathOutsideWorkspace => {
                Err(SomaError::InvalidRequest(format!(
                    "path outside workspace sandbox: {rel} (use a workspace-relative path instead)"
                )))
            }
            crate::sandbox::SandboxViolationKind::InvalidWorkspace
                if violation.detail.contains("path not found") =>
            {
                Err(SomaError::InvalidRequest(format!("path not found: {rel}")))
            }
            _ => Err(SomaError::InvalidRequest(violation.to_string())),
        },
    }
}

/// Normalizes a workspace-relative or workspace-internal absolute path into a forward-slash
/// workspace-relative path for glob/allowlist policy matching.
pub(crate) fn normalize_workspace_rel_for_policy(root: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ".".to_string();
    }
    if let Ok(resolved) = crate::sandbox::validate_workspace_path(root, Path::new(trimmed), true)
        && let Ok(canon_root) = fs::canonicalize(root)
        && let Ok(rel) = resolved.strip_prefix(&canon_root)
    {
        let s = rel.to_string_lossy().replace('\\', "/");
        return if s.is_empty() { ".".to_string() } else { s };
    }
    trimmed.replace('\\', "/")
}

/// Generates a compact, readable unified diff between `old_text` and `new_text`.
#[must_use]
pub fn build_unified_diff(path: &str, old_text: &str, new_text: &str) -> String {
    build_multi_hunk_unified_diff(path, old_text, new_text, 3)
}

/// Splits a tool discovery query into deduplicated lowercase alphanumeric tokens.
#[must_use]
pub(crate) fn tokenize_tool_query(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| !c.is_ascii_alphanumeric()) {
        let tok = raw.to_ascii_lowercase();
        if !tok.is_empty() && seen.insert(tok.clone()) {
            tokens.push(tok);
        }
    }
    tokens
}

/// Computes a multi-token relevance score for a tool directory entry.
#[must_use]
pub(crate) fn score_tool_directory_entry(entry: &ToolDirectoryEntry, tokens: &[String]) -> u32 {
    if tokens.is_empty() {
        return 1;
    }
    let name_lower = entry.name.to_ascii_lowercase();
    let name_segs: Vec<&str> = name_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let summary_lower = entry.summary.to_ascii_lowercase();
    let tags_lower: Vec<String> = entry.tags.iter().map(|t| t.to_ascii_lowercase()).collect();

    let mut total_score = 0u32;
    let mut matched_tokens = 0u32;
    for tok in tokens {
        let mut tok_score = 0u32;
        if name_lower == *tok {
            tok_score += 100;
        }
        if name_segs.contains(&tok.as_str()) {
            tok_score += 15;
        } else if name_lower.contains(tok.as_str()) {
            tok_score += 10;
        }
        if tags_lower.iter().any(|tag| tag == tok) {
            tok_score += 8;
        } else if tags_lower.iter().any(|tag| tag.contains(tok.as_str())) {
            tok_score += 5;
        }
        if summary_lower.contains(tok.as_str()) {
            tok_score += 3;
        }
        if tok_score > 0 {
            matched_tokens += 1;
            total_score += tok_score;
        }
    }
    if matched_tokens == 0 {
        0
    } else {
        total_score + matched_tokens * 20
    }
}

/// Core built-in tools plus `invoke_tool` and `load_tools` kept immutable on Round 1 under
/// progressive tool loading to preserve provider KV cache prefix bytes.
pub const PROGRESSIVE_CORE_TOOLS: &[&str] = &[
    "list_files",
    "read_file",
    "list_symbols",
    "glob_files",
    "search_text",
    "edit_file",
    "write_file",
    "multi_replace",
    "run_command",
    "invoke_tool",
    "load_tools",
];

fn build_builtin_tools() -> (BTreeMap<String, LoadedToolSchema>, Vec<ToolDirectoryEntry>) {
    let specs = vec![
        (
            ToolSchema {
                name: "list_files".to_string(),
                description: "List workspace files.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_entries": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "read_file".to_string(),
                description: "Read file(s) by path/paths, line range, or symbol.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "paths": { "type": "array", "items": { "type": "string" } },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" },
                        "symbol": { "type": "string" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "list_symbols".to_string(),
                description: "List code symbols.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "query": { "type": "string" },
                        "kind": { "type": "string" },
                        "include_glob": { "type": "string" },
                        "max_symbols": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "read".to_string(), "symbols".to_string(), "index".to_string()],
        ),
        (
            ToolSchema {
                name: "search_text".to_string(),
                description: "Search text/regex in workspace.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string" },
                        "path": { "type": "string" },
                        "is_regex": { "type": "boolean" },
                        "case_sensitive": { "type": "boolean" },
                        "include_glob": { "type": "string" },
                        "exclude_glob": { "type": "string" },
                        "max_matches": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "search".to_string()],
        ),
        (
            ToolSchema {
                name: "edit_file".to_string(),
                description: "Exact-match edit in existing file.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "old_str": { "type": "string" },
                        "new_str": { "type": "string" },
                        "replace_all": { "type": "boolean" },
                        "expected_occurrences": { "type": "integer" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string(), "edit".to_string()],
        ),
        (
            ToolSchema {
                name: "multi_replace".to_string(),
                description: "Atomic multi-hunk edit in one or many files.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["old_str", "new_str"],
                                "properties": {
                                    "old_str": { "type": "string" },
                                    "new_str": { "type": "string" },
                                    "replace_all": { "type": "boolean" },
                                    "expected_occurrences": { "type": "integer" },
                                    "start_line": { "type": "integer" },
                                    "end_line": { "type": "integer" }
                                }
                            }
                        },
                        "files": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["path", "edits"],
                                "properties": {
                                    "path": { "type": "string" },
                                    "edits": {
                                        "type": "array",
                                        "items": {
                                            "type": "object",
                                            "required": ["old_str", "new_str"],
                                            "properties": {
                                                "old_str": { "type": "string" },
                                                "new_str": { "type": "string" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string(), "edit".to_string(), "batch".to_string()],
        ),
        (
            ToolSchema {
                name: "write_file".to_string(),
                description: "Write UTF-8 file.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string()],
        ),
        (
            ToolSchema {
                name: "remove_file".to_string(),
                description: "Remove a single regular file inside the workspace (refuses directories, symlinks, .git, and .soma).".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string(), "delete".to_string(), "remove".to_string()],
        ),
        (
            ToolSchema {
                name: "run_command".to_string(),
                description: "Run shell command in workspace.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string" },
                        "timeout_ms": { "type": "integer" }
                    }
                }),
                idempotent: false,
            },
            vec!["exec".to_string(), "shell".to_string()],
        ),
        (
            ToolSchema {
                name: "load_skill".to_string(),
                description: "Load the full body of a discovered SKILL.md skill by name.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string" },
                        "max_bytes": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["skills".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "web_fetch".to_string(),
                description: "Fetch a public HTTP/HTTPS URL as cleaned text with SSRF protection (blocks private/loopback/link-local addresses).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string" },
                        "max_bytes": { "type": "integer" },
                        "timeout_ms": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["web".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "start_background_command".to_string(),
                description: "Start a persistent/long-running command in the workspace under the configured sandbox profile (requires approval).".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["exec".to_string(), "process".to_string()],
        ),
        (
            ToolSchema {
                name: "background_command_status".to_string(),
                description: "Poll status and bounded log tail for a running or finished background command.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["proc_id"],
                    "properties": {
                        "proc_id": { "type": "string" },
                        "tail_lines": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["exec".to_string(), "process".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "stop_background_command".to_string(),
                description: "Terminate a background command and its process tree.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["proc_id"],
                    "properties": {
                        "proc_id": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["exec".to_string(), "process".to_string()],
        ),
        (
            ToolSchema {
                name: "context_recall".to_string(),
                description: "Recall offloaded or folded content from this session's Shadow archive (single-session only; supports fold:index, fold:<id>:catalog, ingress:<call_id>, cut:<id>, fold:<id>#L1-L50; no file paths or cross-session reads).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["find", "read"] },
                        "query": { "type": "string" },
                        "case_sensitive": { "type": "boolean" },
                        "max_hits": { "type": "integer" },
                        "target": { "type": "string" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" },
                        "max_bytes": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["context".to_string(), "shadow".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "compact_context".to_string(),
                description: "Fold older conversation/tool context into a concise summary after archiving the full original segments into this session's Shadow Vault (Fail-Closed).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["fold"] },
                        "title": { "type": "string" },
                        "summary": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["context".to_string(), "compact".to_string()],
        ),
        (
            ToolSchema {
                name: "delegate_subagent".to_string(),
                description: "Delegate an isolated subagent task to the local axon-rs compute pool (127.0.0.1:4771). Defaults to max_cost_tier='free_pool'. Writer tasks require 1..=32 non-empty owned_files and automatically run inside an isolated git worktree.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["prompt"],
                    "additionalProperties": false,
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "Self-contained task assignment for the subagent."
                        },
                        "role": {
                            "type": "string",
                            "enum": ["readonly", "writer"],
                            "description": "Subagent role (defaults to 'readonly')."
                        },
                        "owned_files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Exclusive repo-relative file paths for role='writer' (1..=32 entries required)."
                        },
                        "max_cost_tier": {
                            "type": "string",
                            "description": "Maximum allowed cost tier (defaults to 'free_pool'; paid tiers are blocked unless explicitly enabled)."
                        },
                        "workspace_key": {
                            "type": "string",
                            "description": "Optional repository root path (defaults to active workspace root)."
                        },
                        "async_mode": {
                            "type": "boolean",
                            "description": "Dispatch asynchronously and return job_id immediately (defaults to true)."
                        }
                    }
                }),
                idempotent: false,
            },
            vec![
                "subagent".to_string(),
                "delegate".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "subagent_status".to_string(),
                description: "Query the current status, output summary, and worktree metadata of a delegated axon-rs or local subagent job by job_id.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["job_id"],
                    "additionalProperties": false,
                    "properties": {
                        "job_id": {
                            "type": "string",
                            "description": "Job ID returned by delegate_subagent."
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "subagent".to_string(),
                "status".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "glob_files".to_string(),
                description: "Find files by glob pattern.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["pattern"],
                    "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string" },
                        "sort_by": { "type": "string", "enum": ["path", "mtime"] },
                        "max_results": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "search".to_string(), "glob".to_string()],
        ),
        (
            ToolSchema {
                name: "git_status".to_string(),
                description: "Show workspace git branch, HEAD SHA, and changed files (read-only, no shell approval).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({ "type": "object", "properties": {} }),
                idempotent: true,
            },
            vec!["git".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "git_diff".to_string(),
                description: "Show workspace git diff (read-only, optional path and staged flag, no shell approval).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "staged": { "type": "boolean" },
                        "max_bytes": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["git".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "todo_write".to_string(),
                description: "Replace the session structured task checklist (statuses: pending, in_progress, completed).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["todos"],
                    "properties": {
                        "todos": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id", "content", "status"],
                                "properties": {
                                    "id": { "type": "string" },
                                    "content": { "type": "string" },
                                    "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                                }
                            }
                        }
                    }
                }),
                idempotent: false,
            },
            vec!["session".to_string(), "todo".to_string()],
        ),
        (
            ToolSchema {
                name: "ask_user".to_string(),
                description: "Ask the user a structured clarifying question and pause until answered.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["question"],
                    "properties": {
                        "question": { "type": "string" },
                        "options": { "type": "array", "items": { "type": "string" } },
                        "context": { "type": "string" },
                        "allow_freeform": { "type": "boolean" }
                    }
                }),
                idempotent: false,
            },
            vec!["session".to_string(), "clarify".to_string()],
        ),
        (
            ToolSchema {
                name: "lsp_diagnostics".to_string(),
                description: "Get real-time LSP compiler/type diagnostics for a file or the workspace (gracefully degrades if server absent).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_items": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["lsp".to_string(), "diagnostics".to_string()],
        ),
        (
            ToolSchema {
                name: "lsp_definition".to_string(),
                description: "Jump to symbol definition via LSP (1-based line and character).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "line", "character"],
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "character": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["lsp".to_string(), "navigation".to_string()],
        ),
        (
            ToolSchema {
                name: "lsp_references".to_string(),
                description: "Find symbol references across the workspace via LSP (1-based line and character).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "line", "character"],
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "character": { "type": "integer" },
                        "include_declaration": { "type": "boolean" }
                    }
                }),
                idempotent: true,
            },
            vec!["lsp".to_string(), "navigation".to_string()],
        ),
        (
            ToolSchema {
                name: "enter_plan_mode".to_string(),
                description: "Switch session into read-only Plan mode to investigate and draft an implementation plan before editing.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "reason": { "type": "string" },
                        "target_permission_mode": { "type": "string", "enum": ["plan_only", "safe_auto", "auto_edit", "ask_all"] }
                    }
                }),
                idempotent: false,
            },
            vec!["plan".to_string(), "session".to_string()],
        ),
        (
            ToolSchema {
                name: "submit_plan".to_string(),
                description: "Persist the drafted plan to .soma/plans/<session>-<turn>.md and pause for user review/approval.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["summary", "markdown"],
                    "properties": {
                        "title": { "type": "string" },
                        "summary": { "type": "string" },
                        "markdown": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["plan".to_string(), "session".to_string()],
        ),
        (
            ToolSchema {
                name: "wait_subagent".to_string(),
                description: "Wait without busy-polling until any or all delegated subagent job_ids reach a terminal state (completed/failed) or timeout_ms elapses.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["job_ids"],
                    "additionalProperties": false,
                    "properties": {
                        "job_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "maxItems": 32,
                            "description": "One or more job IDs returned by delegate_subagent."
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["any", "all"],
                            "description": "Wait mode: 'any' returns when the first job finishes; 'all' waits for every job (default 'any')."
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 50,
                            "maximum": 300000,
                            "description": "Maximum wait duration in milliseconds (default 30000)."
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "subagent".to_string(),
                "wait".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "review_subagent_diff".to_string(),
                description: "Inspect git status, diff summary, unified diff, and owned_files boundary compliance of a completed writer subagent's isolated git worktree before deciding to apply or reject.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["job_id"],
                    "additionalProperties": false,
                    "properties": {
                        "job_id": {
                            "type": "string",
                            "description": "Job ID of a writer subagent whose worktree diff should be reviewed."
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "subagent".to_string(),
                "diff".to_string(),
                "review".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "plan_validate_dag".to_string(),
                description: "Validate a parallel plan execution DAG of slices (owned_files exclusivity, missing deps, cycles, traversal) and return deterministic parallel waves.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["slices"],
                    "additionalProperties": false,
                    "properties": {
                        "slices": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "required": ["slice_id", "title", "owned_files"],
                                "properties": {
                                    "slice_id": { "type": "string" },
                                    "title": { "type": "string" },
                                    "owned_files": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    },
                                    "depends_on": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    }
                                }
                            }
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "plan".to_string(),
                "dag".to_string(),
                "parallel".to_string(),
                "validate".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "race_worktree_candidates".to_string(),
                description: "Evaluate 2..=3 isolated git worktree candidates against owned_files boundaries and a sandboxed verify_command, returning a BestOfNSelectionReport (never auto-merges).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["candidates", "verify_command"],
                    "additionalProperties": false,
                    "properties": {
                        "candidates": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 3,
                            "items": {
                                "type": "object",
                                "required": ["candidate_id", "worktree_path"],
                                "properties": {
                                    "candidate_id": { "type": "string" },
                                    "worktree_path": { "type": "string" },
                                    "branch": { "type": "string" },
                                    "owned_files": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    },
                                    "generation_duration_ms": { "type": "integer" },
                                    "slot_id": { "type": "string" },
                                    "model_id": { "type": "string" }
                                }
                            }
                        },
                        "verify_command": { "type": "string" },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 600000
                        }
                    }
                }),
                idempotent: false,
            },
            vec![
                "race".to_string(),
                "worktree".to_string(),
                "best_of_n".to_string(),
                "subagent".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "invoke_tool".to_string(),
                description: "Call extended/MCP tool by name.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string" },
                        "arguments": { "type": "object" }
                    }
                }),
                idempotent: false,
            },
            vec![
                "tools".to_string(),
                "dispatch".to_string(),
                "invoke".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "load_tools".to_string(),
                description: "Discover extended/MCP tools (git, remove, LSP).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "names": { "type": "array", "items": { "type": "string" } },
                        "query": { "type": "string" },
                        "list_all": { "type": "boolean" }
                    }
                }),
                idempotent: true,
            },
            vec![
                "tools".to_string(),
                "schema".to_string(),
                "discovery".to_string(),
            ],
        ),
    ];

    let mut tools = BTreeMap::new();
    let mut directory = Vec::new();
    for (schema, tags) in specs {
        let entry = ToolDirectoryEntry {
            name: schema.name.clone(),
            summary: schema.description.clone(),
            access_mode: schema.access_mode,
            tags,
        };
        let loaded = LoadedToolSchema::from_schema(schema).expect("valid builtin schema");
        tools.insert(entry.name.clone(), loaded);
        directory.push(entry);
    }
    (tools, directory)
}

fn extract_multi_replace_paths(args: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(p) = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        paths.push(p.to_string());
    }
    if let Some(files) = args.get("files").and_then(Value::as_array) {
        for item in files {
            if let Some(p) = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(p.to_string());
            }
        }
    }
    paths
}

fn require_string_arg(args: &Value, key: &str) -> Result<String, SomaError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| SomaError::InvalidRequest(format!("missing string argument '{key}'")))
}

fn optional_usize_arg(args: &Value, key: &str) -> Result<Option<usize>, SomaError> {
    let Some(val) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(n) = val.as_u64() else {
        return Err(SomaError::InvalidRequest(format!(
            "argument '{key}' must be a non-negative integer"
        )));
    };
    Ok(Some(n as usize))
}

fn path_explicitly_targets_soma(rel: &str, pattern: Option<&str>) -> bool {
    let seg_is_soma = |s: &str| s.split(['/', '\\']).any(|seg| seg == ".soma");
    if seg_is_soma(rel) {
        return true;
    }
    if let Some(pat) = pattern {
        let norm = pat.replace('\\', "/");
        if norm.contains(".soma/") || seg_is_soma(&norm) {
            return true;
        }
    }
    false
}

fn exec_glob_files(root: &Path, args: &Value) -> Result<String, SomaError> {
    let pattern = require_string_arg(args, "pattern")?;
    let trimmed_pattern = pattern.trim();
    if trimmed_pattern.is_empty() {
        return Err(SomaError::InvalidRequest(
            "glob pattern must not be empty".to_string(),
        ));
    }
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let respect_gitignore = args
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let sort_by = args
        .get("sort_by")
        .and_then(Value::as_str)
        .unwrap_or("path")
        .trim()
        .to_ascii_lowercase();
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_LIST_ENTRIES, |v| (v as usize).clamp(1, 500));

    let include_soma = path_explicitly_targets_soma(rel, Some(trimmed_pattern));
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let mut matches = gather_target_files(
        &canon_root,
        &dir,
        respect_gitignore,
        Some(trimmed_pattern),
        None,
        include_soma,
    );

    if sort_by == "mtime" {
        let mut keyed: Vec<(std::time::SystemTime, String)> = matches
            .into_iter()
            .map(|p| {
                let mtime = fs::metadata(canon_root.join(&p))
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (mtime, p)
            })
            .collect();
        keyed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        matches = keyed.into_iter().map(|(_, p)| p).collect();
    } else {
        matches.sort();
    }

    if matches.is_empty() {
        return Ok("(no matches)".to_string());
    }
    let total = matches.len();
    let truncated = total > max_results;
    matches.truncate(max_results);
    let mut out = matches.join("\n");
    if truncated {
        out.push_str(&format!(
            "\n... [truncated: showing {max_results} of {total} matches]"
        ));
    }
    Ok(out)
}

fn exec_list_files(root: &Path, args: &Value) -> Result<String, SomaError> {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_LIST_ENTRIES, |v| {
            (v as usize).clamp(1, DEFAULT_MAX_LIST_ENTRIES)
        });
    let include_soma = path_explicitly_targets_soma(rel, None);
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let mut visited = HashSet::new();
    visited.insert(dir.clone());
    let mut out = Vec::new();
    collect_files(
        &canon_root,
        &dir,
        max_entries,
        include_soma,
        &mut visited,
        &mut out,
    );
    Ok(if out.is_empty() {
        "(empty)".to_string()
    } else {
        out.join("\n")
    })
}

fn collect_files(
    canon_root: &Path,
    dir: &Path,
    limit: usize,
    include_soma: bool,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(canon_entry) = fs::canonicalize(&path) else {
            // Skip dangling symlinks or unreadable entries.
            continue;
        };
        if !canon_entry.starts_with(canon_root) {
            continue;
        }
        let is_dir = if meta.file_type().is_symlink() {
            canon_entry.is_dir()
        } else {
            meta.is_dir()
        };
        if is_dir {
            if SKIP_DIRS.contains(&name)
                || (name == ".soma" && !include_soma)
                || !visited_dirs.insert(canon_entry.clone())
            {
                continue;
            }
            collect_files(
                canon_root,
                &canon_entry,
                limit,
                include_soma,
                visited_dirs,
                out,
            );
        } else if let Ok(rel) = path.strip_prefix(canon_root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

const MAX_READ_FILE_BATCH_PATHS: usize = 16;

fn exec_read_file(root: &Path, args: &Value) -> Result<String, SomaError> {
    if let Some(paths_val) = args.get("paths").filter(|v| !v.is_null()) {
        return exec_read_file_batch(root, paths_val, args);
    }
    let rel = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| {
            SomaError::InvalidRequest("read_file requires 'path' or non-empty 'paths'".to_string())
        })?;
    exec_read_single_file(root, &rel, args)
}

fn exec_read_file_batch(root: &Path, paths_val: &Value, args: &Value) -> Result<String, SomaError> {
    let arr = paths_val.as_array().ok_or_else(|| {
        SomaError::InvalidRequest("read_file 'paths' must be an array of strings".to_string())
    })?;
    if arr.is_empty() {
        return Err(SomaError::InvalidRequest(
            "read_file 'paths' must not be empty".to_string(),
        ));
    }
    if arr.len() > MAX_READ_FILE_BATCH_PATHS {
        return Err(SomaError::InvalidRequest(format!(
            "read_file 'paths' accepts at most {MAX_READ_FILE_BATCH_PATHS} paths, got {}",
            arr.len()
        )));
    }

    // Fail-closed security pre-pass: any out-of-workspace/escape path rejects the entire batch.
    let mut validated = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let raw = item
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SomaError::InvalidRequest(format!(
                    "read_file 'paths[{idx}]' must be a non-empty string"
                ))
            })?;
        let candidate = resolve_safe_path(root, raw, true)?;
        validated.push((raw.to_string(), candidate));
    }

    let start_arg = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).max(1));
    let end_arg = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    let mut sections = Vec::with_capacity(validated.len());
    for (raw, candidate) in validated {
        let display_rel = normalize_workspace_rel_for_policy(root, &raw);
        if !candidate.exists() {
            sections.push(format!("=== {display_rel} ===\n[error: path not found]"));
            continue;
        }
        let target = resolve_safe_path(root, &raw, false)?;
        if !target.is_file() {
            sections.push(format!(
                "=== {display_rel} ===\n[error: path is a directory]"
            ));
            continue;
        }
        let text = match fs::read_to_string(&target) {
            Ok(t) => t,
            Err(err) => {
                sections.push(format!(
                    "=== {display_rel} ===\n[error: read failed: {err}]"
                ));
                continue;
            }
        };
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();
        if total_lines == 0 {
            sections.push(format!("=== {display_rel} (empty file) ==="));
            continue;
        }
        let start_1 = start_arg.unwrap_or(1);
        if start_1 > total_lines {
            sections.push(format!(
                "=== {display_rel} (lines {start_1}..={start_1} out of range; file has {total_lines} lines) ==="
            ));
            continue;
        }
        let max_end_1 = match end_arg {
            Some(end_1) if end_1 < start_1 => {
                sections.push(format!(
                    "=== {display_rel} (empty range of {total_lines} lines) ==="
                ));
                continue;
            }
            Some(end_1) => end_1
                .min(start_1.saturating_add(MAX_READ_FILE_LINES - 1))
                .min(total_lines),
            None => start_1
                .saturating_add(DEFAULT_READ_FILE_MAX_LINES - 1)
                .min(total_lines),
        };
        let mut body_lines = Vec::with_capacity(max_end_1 - start_1 + 1);
        let mut body_bytes = 0usize;
        let mut actual_end_1 = start_1.saturating_sub(1);
        let mut byte_capped = false;
        for line_no in start_1..=max_end_1 {
            let formatted = format!("L{line_no}: {}", lines[line_no - 1]);
            let added_bytes = formatted.len() + usize::from(!body_lines.is_empty());
            if body_bytes + added_bytes > MAX_READ_FILE_BYTES {
                if body_lines.is_empty() {
                    let cut = floor_char_boundary(&formatted, MAX_READ_FILE_BYTES);
                    body_lines.push(formatted[..cut].to_string());
                    actual_end_1 = line_no;
                }
                byte_capped = true;
                break;
            }
            body_bytes += added_bytes;
            body_lines.push(formatted);
            actual_end_1 = line_no;
        }
        let mut section =
            format!("=== {display_rel} (lines {start_1}..={actual_end_1} of {total_lines}) ===");
        if !body_lines.is_empty() {
            section.push('\n');
            section.push_str(&body_lines.join("\n"));
        }
        if actual_end_1 < total_lines && (byte_capped || end_arg.is_none()) {
            section.push_str(&format!(
                "\n... [{} more lines; pass start_line={} to continue]",
                total_lines - actual_end_1,
                actual_end_1 + 1
            ));
        }
        sections.push(section);
    }

    Ok(sections.join("\n\n"))
}

fn exec_read_single_file(root: &Path, rel: &str, args: &Value) -> Result<String, SomaError> {
    let target = resolve_safe_path(root, rel, false)?;
    let text = fs::read_to_string(&target)
        .map_err(|err| SomaError::Io(format!("read '{rel}' failed: {err}")))?;
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    if total_lines == 0 {
        return Ok(format!("// {rel} (empty file)"));
    }

    let mut start_arg = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).max(1));
    let mut end_arg = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    if let Some(sym_query) = args
        .get("symbol")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && (start_arg.is_none() || end_arg.is_none())
    {
        let symbols = extract_symbols(rel, &text);
        let exact: Vec<_> = symbols.iter().filter(|s| s.name == sym_query).collect();
        let matched = if !exact.is_empty() {
            exact
        } else {
            let needle = sym_query.to_ascii_lowercase();
            symbols
                .iter()
                .filter(|s| s.name.to_ascii_lowercase().contains(&needle))
                .collect()
        };
        match matched.len() {
            1 => {
                start_arg = Some(matched[0].start_line.max(1));
                end_arg = Some(matched[0].end_line.max(matched[0].start_line));
            }
            0 => {
                let sample: Vec<String> = symbols
                    .iter()
                    .take(20)
                    .map(|s| format!("{} (L{}..L{})", s.name, s.start_line, s.end_line))
                    .collect();
                let hint = if sample.is_empty() {
                    "no symbols indexed for this file".to_string()
                } else {
                    format!("available symbols: {}", sample.join(", "))
                };
                return Err(SomaError::InvalidRequest(format!(
                    "symbol '{sym_query}' not found in '{rel}'; {hint}"
                )));
            }
            count => {
                let list: Vec<String> = matched
                    .iter()
                    .take(20)
                    .map(|s| {
                        let owner = s
                            .container
                            .as_deref()
                            .map(|c| format!(" [{c}]"))
                            .unwrap_or_default();
                        format!(
                            "{} {}{owner} (L{}..L{})",
                            s.kind.as_str(),
                            s.name,
                            s.start_line,
                            s.end_line
                        )
                    })
                    .collect();
                return Err(SomaError::InvalidRequest(format!(
                    "symbol '{sym_query}' matched {count} entries in '{rel}'; pass start_line/end_line: {}",
                    list.join(", ")
                )));
            }
        }
    }

    let start_1 = start_arg.unwrap_or(1);
    let requested_end_1 = end_arg;

    if start_1 > total_lines {
        return Ok(format!(
            "// {rel} (lines {start_1}..={start_1} out of range; file has {total_lines} lines)"
        ));
    }

    let max_end_1 = match requested_end_1 {
        Some(end_1) if end_1 < start_1 => {
            return Ok(format!("// {rel} (empty range of {total_lines} lines)"));
        }
        Some(end_1) => end_1
            .min(start_1.saturating_add(MAX_READ_FILE_LINES - 1))
            .min(total_lines),
        None => start_1
            .saturating_add(DEFAULT_READ_FILE_MAX_LINES - 1)
            .min(total_lines),
    };

    let mut body_lines = Vec::new();
    let mut body_bytes = 0usize;
    let mut actual_end_1 = start_1.saturating_sub(1);
    let mut byte_capped = false;

    for line_no in start_1..=max_end_1 {
        let formatted = format!("L{line_no}: {}", lines[line_no - 1]);
        let added_bytes = formatted.len() + usize::from(!body_lines.is_empty());
        if body_bytes + added_bytes > MAX_READ_FILE_BYTES {
            if body_lines.is_empty() {
                let cut = floor_char_boundary(&formatted, MAX_READ_FILE_BYTES);
                body_lines.push(formatted[..cut].to_string());
                actual_end_1 = line_no;
            }
            byte_capped = true;
            break;
        }
        body_bytes += added_bytes;
        body_lines.push(formatted);
        actual_end_1 = line_no;
    }

    let mut out = format!("// {rel} (lines {start_1}..={actual_end_1} of {total_lines})");
    if !body_lines.is_empty() {
        out.push('\n');
        out.push_str(&body_lines.join("\n"));
    }

    let truncated = actual_end_1 < total_lines
        && (byte_capped
            || requested_end_1.is_none()
            || requested_end_1.is_some_and(|req_end| req_end.min(total_lines) > actual_end_1));
    if truncated {
        let remaining = total_lines - actual_end_1;
        let next_start = actual_end_1 + 1;
        out.push_str(&format!(
            "\n... [{remaining} more lines; pass start_line={next_start} to continue]"
        ));
    } else if byte_capped {
        out.push_str("\n... [line truncated at 64 KiB]");
    }

    Ok(out)
}

fn collect_search_files(
    canon_root: &Path,
    dir: &Path,
    limit: usize,
    include_soma: bool,
    mut gitignore: Option<&mut GitIgnoreStack>,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(canon_entry) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon_entry.starts_with(canon_root) {
            continue;
        }
        let is_dir = if meta.file_type().is_symlink() {
            canon_entry.is_dir()
        } else {
            meta.is_dir()
        };
        let Ok(rel_path) = path.strip_prefix(canon_root) else {
            continue;
        };
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        if is_dir {
            if SKIP_DIRS.contains(&name)
                || (name == ".soma" && !include_soma)
                || !visited_dirs.insert(canon_entry.clone())
            {
                continue;
            }
            if let Some(ig) = gitignore.as_deref()
                && ig.is_ignored(&rel, true)
            {
                continue;
            }
            let saved_rules = gitignore.as_deref().map(GitIgnoreStack::rule_count);
            if let Some(ig) = gitignore.as_deref_mut() {
                ig.push_dir(canon_root, &path);
            }
            collect_search_files(
                canon_root,
                &canon_entry,
                limit,
                include_soma,
                gitignore.as_deref_mut(),
                visited_dirs,
                out,
            );
            if let (Some(ig), Some(saved)) = (gitignore.as_deref_mut(), saved_rules) {
                ig.truncate_rules(saved);
            }
        } else {
            if let Some(ig) = gitignore.as_deref()
                && ig.is_ignored(&rel, false)
            {
                continue;
            }
            out.push(rel);
        }
    }
}

fn collect_symbols_in_path(
    root: &Path,
    rel: &str,
    query: Option<&str>,
    kind_filter: Option<SymbolKind>,
    include_glob: Option<&str>,
    exclude_glob: Option<&str>,
    respect_gitignore: bool,
    max_symbols: usize,
) -> Result<(Vec<(String, CodeSymbol)>, bool), SomaError> {
    let include_soma = path_explicitly_targets_soma(rel, include_glob);
    let target = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let files = gather_target_files(
        &canon_root,
        &target,
        respect_gitignore,
        include_glob,
        exclude_glob,
        include_soma,
    );

    let q_lower = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut out = Vec::new();
    let mut truncated = false;

    for rel_file in files {
        if detect_symbol_language(&rel_file).is_none() {
            continue;
        }
        let full = canon_root.join(&rel_file);
        let Ok(canon_file) = fs::canonicalize(&full) else {
            continue;
        };
        if !canon_file.starts_with(&canon_root) {
            continue;
        }
        let Some(content) = read_searchable_text(&canon_file) else {
            continue;
        };
        for sym in extract_symbols(&rel_file, &content) {
            if let Some(expected_kind) = kind_filter
                && sym.kind != expected_kind
            {
                continue;
            }
            if let Some(ql) = &q_lower
                && !sym.name.to_ascii_lowercase().contains(ql)
                && !sym
                    .container
                    .as_deref()
                    .is_some_and(|c| c.to_ascii_lowercase().contains(ql))
            {
                continue;
            }
            if out.len() >= max_symbols {
                truncated = true;
                return Ok((out, truncated));
            }
            out.push((rel_file.clone(), sym));
        }
    }

    Ok((out, truncated))
}

fn gather_target_files(
    canon_root: &Path,
    target: &Path,
    respect_gitignore: bool,
    include_glob: Option<&str>,
    exclude_glob: Option<&str>,
    include_soma: bool,
) -> Vec<String> {
    let mut files = Vec::new();
    if target.is_file() {
        let rel = target
            .strip_prefix(canon_root)
            .unwrap_or(target)
            .to_string_lossy()
            .replace('\\', "/");
        files.push(rel);
    } else if respect_gitignore {
        let mut gitignore = GitIgnoreStack::load_for_root(canon_root);
        if let Ok(rel_dir) = target.strip_prefix(canon_root) {
            let mut cur = canon_root.to_path_buf();
            for comp in rel_dir.components() {
                cur.push(comp);
                if cur != canon_root {
                    gitignore.push_dir(canon_root, &cur);
                }
            }
        }
        let mut visited = HashSet::new();
        visited.insert(target.to_path_buf());
        collect_search_files(
            canon_root,
            target,
            MAX_SEARCH_FILES,
            include_soma,
            Some(&mut gitignore),
            &mut visited,
            &mut files,
        );
    } else {
        let mut visited = HashSet::new();
        visited.insert(target.to_path_buf());
        collect_search_files(
            canon_root,
            target,
            MAX_SEARCH_FILES,
            include_soma,
            None,
            &mut visited,
            &mut files,
        );
    }

    files.retain(|rel_file| {
        if let Some(pat) = include_glob
            && !glob_matches(pat, rel_file)
        {
            return false;
        }
        if let Some(pat) = exclude_glob
            && glob_matches(pat, rel_file)
        {
            return false;
        }
        true
    });
    files.sort();
    files
}

fn exec_list_symbols(root: &Path, args: &Value) -> Result<String, SomaError> {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let query = args.get("query").and_then(Value::as_str);
    let kind_filter = match args
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(
            parse_symbol_kind(raw)
                .ok_or_else(|| SomaError::InvalidRequest(format!("unknown symbol kind '{raw}'")))?,
        ),
        None => None,
    };
    let include_glob = args
        .get("include_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let exclude_glob = args
        .get("exclude_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let respect_gitignore = args
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_symbols = args
        .get("max_symbols")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_SYMBOLS, |v| {
            (v as usize).clamp(1, MAX_SYMBOLS_LIMIT)
        });

    let (items, truncated) = collect_symbols_in_path(
        root,
        rel,
        query,
        kind_filter,
        include_glob,
        exclude_glob,
        respect_gitignore,
        max_symbols,
    )?;

    if items.is_empty() {
        return Ok("(no symbols)".to_string());
    }

    let mut grouped: BTreeMap<String, Vec<CodeSymbol>> = BTreeMap::new();
    for (file, sym) in items {
        grouped.entry(file).or_default().push(sym);
    }

    let mut sections = Vec::with_capacity(grouped.len());
    for (file, syms) in grouped {
        sections.push(format_symbol_outline(&file, &syms));
    }
    let mut out = sections.join("\n\n");
    if truncated {
        out.push_str(&format!(
            "\n... [truncated at max_symbols={max_symbols}; narrow path, query, kind, or include_glob]"
        ));
    }
    Ok(out)
}

fn read_searchable_text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_SEARCH_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
    if bytes[..sniff_len].contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

const MAX_SEARCH_LINE_PREVIEW_BYTES: usize = 240;

fn ceil_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn find_first_match_span(
    line: &str,
    query: &str,
    q_lower: Option<&str>,
    regex: Option<&SimpleRegex>,
) -> Option<(usize, usize)> {
    if let Some(re) = regex {
        re.find(line).map(|(s, e)| (s, e.saturating_sub(s).max(1)))
    } else if let Some(ql) = q_lower {
        line.to_ascii_lowercase()
            .find(ql)
            .map(|s| (s, ql.len().max(1)))
    } else {
        line.find(query).map(|s| (s, query.len().max(1)))
    }
}

fn format_search_line_window(line: &str, match_byte: usize, match_len: usize) -> String {
    if line.len() <= MAX_SEARCH_LINE_PREVIEW_BYTES {
        return line.to_string();
    }
    let clamped_match = match_byte.min(line.len());
    let match_end = clamped_match.saturating_add(match_len).min(line.len());
    if match_end <= MAX_SEARCH_LINE_PREVIEW_BYTES {
        let end = floor_char_boundary(line, MAX_SEARCH_LINE_PREVIEW_BYTES);
        return format!("{}... [clipped; match_byte={clamped_match}]", &line[..end]);
    }
    let half = MAX_SEARCH_LINE_PREVIEW_BYTES / 2;
    let mut start = ceil_char_boundary(line, clamped_match.saturating_sub(half));
    if start > clamped_match {
        start = floor_char_boundary(line, clamped_match);
    }
    let desired_end = start
        .saturating_add(MAX_SEARCH_LINE_PREVIEW_BYTES)
        .max(match_end)
        .min(line.len());
    let mut end = floor_char_boundary(line, desired_end);
    if end < match_end {
        end = ceil_char_boundary(line, match_end);
    }
    let prefix = if start > 0 { "..." } else { "" };
    let suffix = if end < line.len() { "..." } else { "" };
    format!(
        "{prefix}{}{suffix} [clipped; match_byte={clamped_match}]",
        &line[start..end]
    )
}

fn exec_search_text(root: &Path, args: &Value) -> Result<String, SomaError> {
    let query = require_string_arg(args, "query")?;
    if query.is_empty() {
        return Err(SomaError::InvalidRequest(
            "search query must not be empty".to_string(),
        ));
    }
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let is_regex = args
        .get("is_regex")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let case_sensitive = args
        .get("case_sensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_glob = args
        .get("include_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let exclude_glob = args
        .get("exclude_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let respect_gitignore = args
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_matches = args
        .get("max_matches")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_SEARCH_MATCHES, |v| {
            (v as usize).clamp(1, MAX_SEARCH_MATCHES_LIMIT)
        });
    let max_matches_per_file = args
        .get("max_matches_per_file")
        .and_then(Value::as_u64)
        .map_or_else(
            || DEFAULT_MAX_MATCHES_PER_FILE.min(max_matches),
            |v| (v as usize).clamp(1, max_matches),
        );
    let prioritize_definitions = args
        .get("prioritize_definitions")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let regex = if is_regex {
        Some(
            SimpleRegex::compile(&query, !case_sensitive).map_err(|err| {
                SomaError::InvalidRequest(format!("invalid search regex '{query}': {err}"))
            })?,
        )
    } else {
        None
    };

    let include_soma = path_explicitly_targets_soma(rel, include_glob);
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let files = gather_target_files(
        &canon_root,
        &dir,
        respect_gitignore,
        include_glob,
        exclude_glob,
        include_soma,
    );

    let q_lower = (!is_regex && !case_sensitive).then(|| query.to_ascii_lowercase());
    let mut all_hits: Vec<(u8, String, usize, String)> = Vec::new();
    let mut total_matches_found = 0usize;
    let mut files_with_hits = 0usize;
    let mut truncated_per_file = false;
    let mut truncated_candidates = false;

    for rel_file in files {
        let full = canon_root.join(&rel_file);
        let Ok(canon_file) = fs::canonicalize(&full) else {
            continue;
        };
        if !canon_file.starts_with(&canon_root) {
            continue;
        }
        let Some(content) = read_searchable_text(&canon_file) else {
            continue;
        };
        let mut file_hits: Vec<(u8, usize, String)> = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if let Some((match_byte, match_len)) =
                find_first_match_span(line, &query, q_lower.as_deref(), regex.as_ref())
            {
                let score = if prioritize_definitions {
                    score_search_match(&rel_file, line, &query, regex.as_ref())
                } else {
                    1
                };
                let preview_line = format_search_line_window(line, match_byte, match_len);
                file_hits.push((score, idx + 1, preview_line));
            }
        }
        if file_hits.is_empty() {
            continue;
        }
        files_with_hits += 1;
        total_matches_found += file_hits.len();
        if file_hits.len() > max_matches_per_file {
            truncated_per_file = true;
            if prioritize_definitions {
                file_hits.sort_by_key(|(score, line_no, _)| (Reverse(*score), *line_no));
            }
            file_hits.truncate(max_matches_per_file);
        }
        for (score, line_no, line) in file_hits {
            if all_hits.len() < MAX_SEARCH_CANDIDATES {
                all_hits.push((score, rel_file.clone(), line_no, line));
            } else {
                truncated_candidates = true;
            }
        }
    }

    if all_hits.is_empty() {
        return Ok("(no matches)".to_string());
    }

    if prioritize_definitions {
        all_hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
    } else {
        all_hits.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
    }

    let truncated_global = all_hits.len() > max_matches;
    all_hits.truncate(max_matches);
    let shown = all_hits.len();

    let mut out = all_hits
        .into_iter()
        .map(|(_, rel_file, line_no, line)| format!("{rel_file}:{line_no}: {line}"))
        .collect::<Vec<_>>()
        .join("\n");

    if truncated_per_file || truncated_global || truncated_candidates {
        out.push_str(&format!(
            "\n... [truncated: showing {shown} of {total_matches_found} matches across {files_with_hits} files (max_matches={max_matches}, max_matches_per_file={max_matches_per_file})]"
        ));
    }

    Ok(out)
}

struct PreparedEdit {
    rel: String,
    target: PathBuf,
    old_text: String,
    new_text: String,
    edit_count: usize,
    normalized_indent_matches: usize,
    edited_ranges: Vec<(usize, usize)>,
}

fn parse_replace_hunk(item: &Value, context: &str) -> Result<ReplaceHunk, SomaError> {
    let old_str = require_string_arg(item, "old_str")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let new_str = require_string_arg(item, "new_str")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let start_line = optional_usize_arg(item, "start_line")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let line_hint = optional_usize_arg(item, "line_hint")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let end_line = optional_usize_arg(item, "end_line")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let expected_occurrences = optional_usize_arg(item, "expected_occurrences")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let replace_all = item
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ReplaceHunk {
        old_str,
        new_str,
        start_line: start_line.or(line_hint),
        end_line,
        expected_occurrences,
        replace_all,
    })
}

fn parse_hunks_array(edits_val: &Value, context: &str) -> Result<Vec<ReplaceHunk>, SomaError> {
    let Some(edits_arr) = edits_val.as_array() else {
        return Err(SomaError::InvalidRequest(format!(
            "{context} 'edits' must be an array"
        )));
    };
    if edits_arr.is_empty() {
        return Err(SomaError::InvalidRequest(format!(
            "{context} 'edits' array must not be empty"
        )));
    }
    let mut hunks = Vec::with_capacity(edits_arr.len());
    for (idx, item) in edits_arr.iter().enumerate() {
        hunks.push(parse_replace_hunk(item, &format!("{context}edits[{idx}]"))?);
    }
    Ok(hunks)
}

fn prepare_single_file_hunks(
    root: &Path,
    rel: String,
    hunks: &[ReplaceHunk],
) -> Result<PreparedEdit, SomaError> {
    let target = resolve_safe_path(root, &rel, false)?;
    if !target.is_file() {
        return Err(SomaError::InvalidRequest(format!(
            "edit target is not a file: {rel}"
        )));
    }
    let old_text = fs::read_to_string(&target)
        .map_err(|err| SomaError::Io(format!("read '{rel}' failed: {err}")))?;
    let result = apply_multi_replace(&rel, &old_text, hunks).map_err(SomaError::InvalidRequest)?;
    Ok(PreparedEdit {
        rel,
        target,
        old_text,
        new_text: result.new_text,
        edit_count: result.applied_replacements,
        normalized_indent_matches: result.normalized_indent_matches,
        edited_ranges: result.edited_ranges,
    })
}

fn prepare_edit_file(root: &Path, args: &Value) -> Result<PreparedEdit, SomaError> {
    let rel = require_string_arg(args, "path")?;
    let hunks = if let Some(edits_val) = args.get("edits").filter(|v| !v.is_null()) {
        parse_hunks_array(edits_val, "edit_file ")?
    } else {
        vec![parse_replace_hunk(args, "edit_file")?]
    };
    prepare_single_file_hunks(root, rel, &hunks)
}

fn prepare_multi_replace(root: &Path, args: &Value) -> Result<Vec<PreparedEdit>, SomaError> {
    if let Some(files_val) = args.get("files").filter(|v| !v.is_null()) {
        let Some(files_arr) = files_val.as_array() else {
            return Err(SomaError::InvalidRequest(
                "multi_replace 'files' must be an array".to_string(),
            ));
        };
        if files_arr.is_empty() {
            return Err(SomaError::InvalidRequest(
                "multi_replace 'files' array must not be empty".to_string(),
            ));
        }

        let mut seen_targets = HashSet::new();
        let mut prepared = Vec::with_capacity(files_arr.len());
        for (idx, item) in files_arr.iter().enumerate() {
            let rel = require_string_arg(item, "path")
                .map_err(|err| SomaError::InvalidRequest(format!("files[{idx}]: {err}")))?;
            let edits_val = item.get("edits").ok_or_else(|| {
                SomaError::InvalidRequest(format!("files[{idx}]: missing 'edits' array"))
            })?;
            let hunks = parse_hunks_array(edits_val, &format!("files[{idx}]."))?;
            let edit = prepare_single_file_hunks(root, rel.clone(), &hunks)?;
            if !seen_targets.insert(edit.target.clone()) {
                return Err(SomaError::InvalidRequest(format!(
                    "multi_replace duplicate target file '{rel}' in 'files' batch"
                )));
            }
            prepared.push(edit);
        }
        return Ok(prepared);
    }

    let rel = require_string_arg(args, "path")?;
    let edits_val = args.get("edits").ok_or_else(|| {
        SomaError::InvalidRequest(
            "multi_replace requires either 'files' or 'path' + 'edits'".to_string(),
        )
    })?;
    let hunks = parse_hunks_array(edits_val, "multi_replace ")?;
    Ok(vec![prepare_single_file_hunks(root, rel, &hunks)?])
}

fn exec_edit_file(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    let prepared = prepare_edit_file(root, args)?;
    fs::write(&prepared.target, prepared.new_text.as_bytes())
        .map_err(|err| SomaError::Io(format!("write '{}' failed: {err}", prepared.rel)))?;
    let diff =
        build_multi_hunk_unified_diff(&prepared.rel, &prepared.old_text, &prepared.new_text, 3);
    let range_suffix = if let (Some(&(s, _)), Some(&(_, e))) = (
        prepared.edited_ranges.first(),
        prepared.edited_ranges.last(),
    ) {
        format!(" (L{s}..=L{e})")
    } else {
        String::new()
    };
    let mut summary = if prepared.normalized_indent_matches > 0 {
        format!(
            "Applied {} edit(s) to {}{range_suffix} [normalized_indent_match={}]",
            prepared.edit_count, prepared.rel, prepared.normalized_indent_matches
        )
    } else {
        format!(
            "Applied {} edit(s) to {}{range_suffix}",
            prepared.edit_count, prepared.rel
        )
    };
    let ctx = format_edited_context_preview(
        &prepared.new_text,
        &prepared.edited_ranges,
        EDIT_CONTEXT_ECHO_LINES,
        EDIT_CONTEXT_ECHO_MAX_BYTES,
    );
    if !ctx.is_empty() {
        summary.push('\n');
        summary.push_str(&ctx);
    }
    Ok((summary, diff))
}

fn exec_multi_replace(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    // Validate and compute ALL files in memory before touching disk.
    let prepared = prepare_multi_replace(root, args)?;
    let mut total_replacements = 0usize;
    let mut total_normalized = 0usize;
    let mut diffs = Vec::with_capacity(prepared.len());
    let file_count = prepared.len();

    for edit in &prepared {
        fs::write(&edit.target, edit.new_text.as_bytes())
            .map_err(|err| SomaError::Io(format!("write '{}' failed: {err}", edit.rel)))?;
        total_replacements += edit.edit_count;
        total_normalized += edit.normalized_indent_matches;
        let diff = build_multi_hunk_unified_diff(&edit.rel, &edit.old_text, &edit.new_text, 3);
        if !diff.is_empty() {
            diffs.push(diff);
        }
    }

    let summary = if total_normalized > 0 {
        format!(
            "Applied {total_replacements} replacement(s) across {file_count} file(s) [normalized_indent_match={total_normalized}]"
        )
    } else {
        format!("Applied {total_replacements} replacement(s) across {file_count} file(s)")
    };
    Ok((summary, diffs.join("\n")))
}

fn exec_write_file(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    let rel = require_string_arg(args, "path")?;
    let content = require_string_arg(args, "content")?;
    let target = resolve_safe_path(root, &rel, true)?;
    let old_text = if target.is_file() {
        fs::read_to_string(&target).unwrap_or_default()
    } else {
        String::new()
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|err| SomaError::Io(err.to_string()))?;
    }
    fs::write(&target, content.as_bytes())
        .map_err(|err| SomaError::Io(format!("write '{rel}' failed: {err}")))?;
    let diff = build_unified_diff(&rel, &old_text, &content);
    let summary = format!("Wrote {} bytes to {rel}", content.len());
    Ok((summary, diff))
}

fn is_protected_remove_rel_path(rel_norm: &str) -> bool {
    rel_norm
        .replace('\\', "/")
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case(".git") || seg.eq_ignore_ascii_case(".soma"))
}

fn is_symlink_or_reparse_meta(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn exec_remove_file(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    let rel = require_string_arg(args, "path")?;
    let rel_norm = normalize_workspace_rel_for_policy(root, &rel);
    if is_protected_remove_rel_path(&rel) || is_protected_remove_rel_path(&rel_norm) {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file refuses to delete protected path '{rel}'"
        )));
    }

    let canon_root = fs::canonicalize(root).map_err(|err| SomaError::Io(err.to_string()))?;
    // Inspect uncanonicalized entry inside canon_root first so symlinks/junctions are refused.
    let direct_path = canon_root.join(&rel_norm);
    if let Ok(direct_meta) = fs::symlink_metadata(&direct_path) {
        if is_symlink_or_reparse_meta(&direct_meta) {
            return Err(SomaError::InvalidRequest(format!(
                "remove_file refuses to delete symlink or reparse point '{rel_norm}'"
            )));
        }
        if !direct_meta.is_file() {
            return Err(SomaError::InvalidRequest(format!(
                "remove_file only deletes regular files, not directory '{rel_norm}'"
            )));
        }
    }

    let canon_target = resolve_safe_path(root, &rel, false)?;
    let canon_rel = canon_target
        .strip_prefix(&canon_root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| rel_norm.clone());
    if is_protected_remove_rel_path(&canon_rel) {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file refuses to delete protected path '{canon_rel}'"
        )));
    }

    let meta = fs::symlink_metadata(&canon_target)
        .map_err(|err| SomaError::Io(format!("stat '{rel_norm}' failed: {err}")))?;
    if is_symlink_or_reparse_meta(&meta) {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file refuses to delete symlink or reparse point '{rel_norm}'"
        )));
    }
    if !meta.is_file() {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file only deletes regular files, not directory '{rel_norm}'"
        )));
    }

    let file_len = meta.len();
    let old_text = if file_len <= 256 * 1024 {
        fs::read_to_string(&canon_target).unwrap_or_default()
    } else {
        String::new()
    };
    let diff = build_unified_diff(&canon_rel, &old_text, "");
    fs::remove_file(&canon_target)
        .map_err(|err| SomaError::Io(format!("remove '{canon_rel}' failed: {err}")))?;
    Ok((format!("Removed file {canon_rel} ({file_len} bytes)"), diff))
}

#[allow(clippy::too_many_arguments)]
fn exec_run_command(
    root: &Path,
    args: &Value,
    profile: crate::sandbox::SandboxProfile,
    fail_closed: bool,
    managed: &crate::sandbox::ManagedSandboxConfig,
    cancel: Option<&axon_gateway::CancelToken>,
    on_chunk: Option<&CommandChunkFn>,
    turn_deadline: Option<Instant>,
) -> Result<
    (
        bool,
        String,
        Option<String>,
        crate::sandbox::SandboxProbeReport,
    ),
    SomaError,
> {
    enum RunOutcome {
        Exited(std::process::ExitStatus),
        TimedOut,
        Cancelled,
        WaitFailed(SomaError),
    }

    let command = require_string_arg(args, "command")?;
    let timeout_ms = effective_command_timeout_ms(
        args.get("timeout_ms").and_then(Value::as_u64),
        turn_deadline,
        Instant::now(),
    );

    // 1. Static command preflight guard (shared with process_manager).
    crate::sandbox::validate_command_policy(root, &command, profile)?;

    // 2. Probe active kernel backend and enforce Fail-Closed gate before launching anything.
    let (probe_report, channel) = crate::sandbox::probe_sandbox_with_config(profile, managed);
    crate::sandbox::enforce_fail_closed(profile, &probe_report, fail_closed)?;

    // 3. Managed LPAC+Job channel (axon-rs :4771 HTTP or Sidecar CLI).
    let mut auth_degraded_reason: Option<String> = None;
    let mut effective_managed = managed.clone();
    if let Some(ref ch) = channel
        && matches!(
            ch,
            crate::sandbox::ManagedChannel::DaemonHttp { .. }
                | crate::sandbox::ManagedChannel::SidecarCli { .. }
        )
    {
        match crate::sandbox::execute_managed_lpac_command(
            ch,
            managed,
            root,
            &command,
            profile,
            timeout_ms,
            MAX_CMD_STREAM_BYTES,
            cancel,
        ) {
            Ok((res, exec_report)) => {
                if let Some(cb) = on_chunk {
                    if !res.stdout.is_empty() {
                        cb("stdout", &res.stdout);
                    }
                    if !res.stderr.is_empty() {
                        cb("stderr", &res.stderr);
                    }
                }
                let mut text = String::new();
                let err_msg = if res.cancelled {
                    text.push_str("exit_code=cancelled\n");
                    Some("command cancelled".to_string())
                } else if res.timed_out {
                    text.push_str(&format!("exit_code=timeout ({timeout_ms}ms)\n"));
                    Some(format!(
                        "command timed out after {timeout_ms}ms and was terminated by Job Object"
                    ))
                } else {
                    let code = res.exit_code.unwrap_or(-1);
                    text.push_str(&format!("exit_code={code}\n"));
                    None
                };
                if !res.stdout.is_empty() {
                    text.push_str(&res.stdout);
                }
                if !res.stderr.is_empty() {
                    if !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str("[stderr]\n");
                    text.push_str(&res.stderr);
                }
                if res.truncated {
                    text.push_str("\n...[truncated]");
                }
                return Ok((res.ok, text.trim_end().to_string(), err_msg, exec_report));
            }
            Err(err)
                if matches!(ch, crate::sandbox::ManagedChannel::DaemonHttp { .. })
                    && profile == crate::sandbox::SandboxProfile::WorkspaceStandard
                    && crate::sandbox::is_daemon_auth_error(&err) =>
            {
                // Safely degrade non-strict WorkspaceStandard runs when daemon auth is rejected.
                effective_managed.daemon_endpoint = None;
                effective_managed.auth_token = None;
                auth_degraded_reason = Some(format!(
                    "managed sandbox daemon auth failed ({err}); degraded to local workspace_standard process confinement (OS kernel isolation not enforced)"
                ));
            }
            Err(err) => return Err(err),
        }
    }

    // 4. Unified local/container sandboxed subprocess path (zero raw shell bypass).
    let (mut prepared, mut report, _ch) = crate::sandbox::prepare_sandboxed_command_with_config(
        root,
        &command,
        profile,
        &effective_managed,
    )?;
    let _script_guard = prepared.cleanup_guard;
    if let Some(reason) = auth_degraded_reason {
        report.degraded_reason = Some(reason);
    }
    crate::sandbox::enforce_fail_closed(profile, &report, fail_closed)?;
    prepared
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = prepared
        .command
        .spawn()
        .map_err(|err| SomaError::Io(format!("spawn sandboxed command failed: {err}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (outcome, stdout_bytes, stderr_bytes) = std::thread::scope(|scope| {
        let stdout_reader =
            scope.spawn(move || read_bounded_stream(stdout_pipe, "stdout", on_chunk));
        let stderr_reader =
            scope.spawn(move || read_bounded_stream(stderr_pipe, "stderr", on_chunk));

        let started = Instant::now();
        let limit = Duration::from_millis(timeout_ms);
        let poll = Duration::from_millis(CMD_POLL_INTERVAL_MS);
        let outcome = loop {
            if cancel.is_some_and(axon_gateway::CancelToken::is_cancelled) {
                break RunOutcome::Cancelled;
            }
            match child.try_wait() {
                Ok(Some(status)) => break RunOutcome::Exited(status),
                Ok(None) => {
                    if started.elapsed() >= limit {
                        break RunOutcome::TimedOut;
                    }
                    std::thread::sleep(poll);
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break RunOutcome::WaitFailed(SomaError::Io(format!(
                        "wait command failed: {err}"
                    )));
                }
            }
        };

        if matches!(outcome, RunOutcome::TimedOut | RunOutcome::Cancelled) {
            let pid = child.id();
            kill_process_tree(pid);
            let _ = child.kill();
            let _ = child.wait();
        }

        let stdout_bytes = stdout_reader.join().unwrap_or_default();
        let stderr_bytes = stderr_reader.join().unwrap_or_default();
        (outcome, stdout_bytes, stderr_bytes)
    });

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);

    let mut text = String::new();
    let (ok, err_msg) = match outcome {
        RunOutcome::WaitFailed(err) => return Err(err),
        RunOutcome::Cancelled => {
            text.push_str("exit_code=cancelled\n");
            (false, Some("command cancelled".to_string()))
        }
        RunOutcome::TimedOut => {
            let msg = format!("command timed out after {timeout_ms}ms and was terminated");
            text.push_str(&format!("exit_code=timeout ({timeout_ms}ms)\n"));
            (false, Some(msg))
        }
        RunOutcome::Exited(status) => {
            let code = status.code().unwrap_or(-1);
            text.push_str(&format!("exit_code={code}\n"));
            (status.success(), None)
        }
    };

    if !stdout.is_empty() {
        text.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&stderr);
    }
    Ok((ok, text.trim_end().to_string(), err_msg, report))
}

fn read_bounded_stream<R: std::io::Read>(
    reader: Option<R>,
    stream_name: &str,
    on_chunk: Option<&CommandChunkFn>,
) -> Vec<u8> {
    let Some(mut r) = reader else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    let mut truncated = false;
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(cb) = on_chunk {
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    cb(stream_name, &chunk);
                }
                if out.len() < MAX_CMD_STREAM_BYTES {
                    let room = MAX_CMD_STREAM_BYTES - out.len();
                    let take = n.min(room);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    if truncated {
        out.extend_from_slice(b"\n...[truncated]");
    }
    out
}

fn kill_process_tree(pid: u32) {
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
        let mut queue = std::collections::VecDeque::new();
        let mut visited = Vec::new();
        queue.push_back(pid);
        while let Some(parent) = queue.pop_front() {
            let Ok(output) = Command::new("pgrep")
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
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if let Ok(child_pid) = line.trim().parse::<u32>()
                    && child_pid != pid
                    && !visited.contains(&child_pid)
                {
                    visited.push(child_pid);
                    queue.push_back(child_pid);
                }
            }
        }
        visited.push(pid);
        for sig in ["-TERM", "-KILL"] {
            let mut cmd = Command::new("kill");
            cmd.arg(sig);
            for p in &visited {
                cmd.arg(p.to_string());
            }
            let _ = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(name: &str) -> LocalWorkspaceOps {
        let path = std::env::temp_dir().join(format!("soma-w2-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        LocalWorkspaceOps::new(path).unwrap()
    }

    #[test]
    fn apply_only_confirmed_owned_files() {
        let ops = workspace("apply");
        let root = ops.workspace_root();
        let source = root.join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("src/new.rs"), "new").unwrap();
        fs::write(source.join("other"), "ignored").unwrap();
        fs::write(root.join("file"), "before").unwrap();
        fs::write(source.join("file"), "after").unwrap();
        let mut req = ApplyWorktreeRequest {
            worktree_path: source.display().to_string(),
            owned_files: vec!["file".into(), "src/new.rs".into()],
            confirmed: false,
        };
        let preview = ops.apply_worktree_files(&req).unwrap();
        assert_eq!(preview.status, "preview");
        assert!(preview.diff_preview.unwrap().contains("after"));
        assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "before");
        assert!(!root.join("src").exists());
        req.confirmed = true;
        req.owned_files.push("../evil.rs".into());
        assert!(ops.apply_worktree_files(&req).is_err());
        assert!(!root.join("src").exists());
        req.owned_files.pop();
        assert_eq!(ops.apply_worktree_files(&req).unwrap().status, "applied");
        assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "after");
        assert_eq!(fs::read_to_string(root.join("src/new.rs")).unwrap(), "new");
        assert!(!root.join("other").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn commit_requires_confirmation() {
        let ops = workspace("commit");
        let root = ops.workspace_root();
        workspace_git(&root, &["init"]).unwrap();
        workspace_git(&root, &["config", "user.name", "Test"]).unwrap();
        workspace_git(&root, &["config", "user.email", "test@example.org"]).unwrap();
        assert!(ops.git_review_diff().unwrap().clean);
        workspace_git(&root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        let before = ops.git_review_diff().unwrap().head_sha;
        fs::write(root.join("file"), "first").unwrap();
        let mut req = GitCommitRequest {
            message: "add file".into(),
            files: vec!["file".into()],
            confirmed: false,
        };
        assert_eq!(ops.git_commit_confirmed(&req).unwrap().status, "preview");
        assert_eq!(ops.git_review_diff().unwrap().head_sha, before);
        assert!(
            workspace_git(&root, &["diff", "--cached"])
                .unwrap()
                .is_empty()
        );
        req.confirmed = true;
        let result = ops.git_commit_confirmed(&req).unwrap();
        let after = ops.git_review_diff().unwrap().head_sha;
        assert_ne!(before, after);
        assert_eq!(result.status, "committed");
        assert_eq!(result.commit_sha, Some(after));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn draft_is_local_even_when_confirmed() {
        let ops = workspace("draft");
        let root = ops.workspace_root();
        workspace_git(&root, &["init"]).unwrap();
        fs::write(root.join("changed file.rs"), "change").unwrap();
        let draft = ops
            .build_pr_draft(&PrDraftRequest {
                base_branch: None,
                title: None,
                confirmed: true,
            })
            .unwrap();
        assert!(!draft.push_executed);
        assert_eq!(draft.base_branch, "main");
        assert!(draft.body_markdown.contains("changed file.rs"));
        fs::remove_dir_all(root).unwrap();
    }
}
