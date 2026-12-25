use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axon_ops_adapter::{
    BatchCallOutcome, BatchCallStatus, BatchExecutor, BatchOutcome, BatchRequest, CapabilityProbe,
    ExecutorPolicy, LoadedToolSchema, OpsCapabilities, OpsError, OpsTransportKind,
    PINNED_DSH_OPS_COMMIT, PINNED_DSH_OPS_VERSION, PinnedCompatibilityReport, ResultHandle,
    ResultStore, RuleBasedExecutorPolicy, SchemaLoader, ToolDirectory, ToolDirectoryEntry,
    reject_legacy_ops_api,
};
use axon_protocol::{
    ExecDecision, ProtocolVersion, ToolAccessMode, ToolCallRequest, ToolSchema, sha256_hex,
};
use parking_lot::RwLock;
use serde_json::{Value, json};

use crate::SomaError;

const DEFAULT_INLINE_BUDGET: usize = 4_096;
const DEFAULT_MAX_LIST_ENTRIES: usize = 200;
const DEFAULT_MAX_SEARCH_MATCHES: usize = 100;
const DEFAULT_CMD_TIMEOUT_MS: u64 = 15_000;
const MIN_CMD_TIMEOUT_MS: u64 = 100;
const MAX_CMD_TIMEOUT_MS: u64 = 120_000;
const MAX_CMD_STREAM_BYTES: usize = 256 * 1024;
const CMD_POLL_INTERVAL_MS: u64 = 15;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// Structured result of executing one approved workspace tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecutionOutput {
    pub ok: bool,
    pub output_preview: String,
    pub offloaded_handle: Option<ResultHandle>,
    pub unified_diff: Option<String>,
    pub error: Option<String>,
    pub duration_ms: u64,
}

/// Sandboxed, policy-gated local workspace implementation of all 6 `axon-ops-adapter` traits.
#[derive(Debug)]
pub struct LocalWorkspaceOps {
    workspace_root: RwLock<PathBuf>,
    policy: RuleBasedExecutorPolicy,
    tools: BTreeMap<String, LoadedToolSchema>,
    directory: Vec<ToolDirectoryEntry>,
    store: RwLock<HashMap<String, String>>,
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
            policy: RuleBasedExecutorPolicy::default(),
            tools,
            directory,
            store: RwLock::new(HashMap::new()),
        })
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

    /// Computes a human-reviewable preview (unified diff or command block) prior to execution.
    pub fn preview_call(&self, call: &ToolCallRequest) -> Result<Option<String>, SomaError> {
        let root = self.workspace_root();
        match call.tool_name.as_str() {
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
        reject_legacy_ops_api(&call.tool_name)
            .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
        let started = Instant::now();
        let root = self.workspace_root();

        let (ok, raw_output, unified_diff, error) = match call.tool_name.as_str() {
            "list_files" => match exec_list_files(&root, &call.arguments) {
                Ok(text) => (true, text, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            "read_file" => match exec_read_file(&root, &call.arguments) {
                Ok(text) => (true, text, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            "search_text" => match exec_search_text(&root, &call.arguments) {
                Ok(text) => (true, text, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            "write_file" => match exec_write_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            "run_command" => match exec_run_command(&root, &call.arguments) {
                Ok((cmd_ok, text, cmd_err)) => (cmd_ok, text, None, cmd_err),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            other => (
                false,
                String::new(),
                None,
                Some(format!("unknown workspace tool: {other}")),
            ),
        };

        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let budget = if inline_byte_budget == 0 {
            DEFAULT_INLINE_BUDGET
        } else {
            inline_byte_budget
        };

        let (output_preview, offloaded_handle) = if raw_output.len() > budget {
            let handle = self
                .put(raw_output)
                .map_err(|err| SomaError::Io(err.to_string()))?;
            let preview = self
                .preview(&handle, budget)
                .map_err(|err| SomaError::Io(err.to_string()))?;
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
        })
    }
}

impl ToolDirectory for LocalWorkspaceOps {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Ok(self.directory.clone())
    }

    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let q = query.trim().to_ascii_lowercase();
        Ok(self
            .directory
            .iter()
            .filter(|t| {
                q.is_empty()
                    || t.name.to_ascii_lowercase().contains(&q)
                    || t.summary.to_ascii_lowercase().contains(&q)
                    || t.tags
                        .iter()
                        .any(|tag| tag.to_ascii_lowercase().contains(&q))
            })
            .cloned()
            .collect())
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
        self.policy.evaluate(call)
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
            transport: OpsTransportKind::InProcessMock,
            protocol_version: ProtocolVersion::CURRENT,
            dsh_ops_version: PINNED_DSH_OPS_VERSION.to_string(),
            dsh_ops_commit: PINNED_DSH_OPS_COMMIT.to_string(),
            supports_batch: true,
            supports_result_offload: true,
            max_concurrency: 1,
        })
    }

    fn verify_pinned_compatibility(&self) -> Result<PinnedCompatibilityReport, OpsError> {
        Ok(PinnedCompatibilityReport {
            compatible: true,
            negotiated_protocol: ProtocolVersion::CURRENT,
            expected_version: PINNED_DSH_OPS_VERSION.to_string(),
            observed_version: PINNED_DSH_OPS_VERSION.to_string(),
            expected_commit: PINNED_DSH_OPS_COMMIT.to_string(),
            observed_commit: PINNED_DSH_OPS_COMMIT.to_string(),
        })
    }
}

impl BatchExecutor for LocalWorkspaceOps {
    fn execute_batch(
        &self,
        req: BatchRequest,
        policy: &dyn ExecutorPolicy,
    ) -> Result<BatchOutcome, OpsError> {
        let mut execution_order = Vec::with_capacity(req.calls.len());
        let mut outcomes = Vec::with_capacity(req.calls.len());

        for item in req.calls {
            reject_legacy_ops_api(&item.call.tool_name)?;
            execution_order.push(item.call.call_id.clone());
            let decision = policy.evaluate(&item.call);
            match &decision {
                ExecDecision::Deny { reason } => {
                    outcomes.push(BatchCallOutcome {
                        call_id: item.call.call_id,
                        tool_name: item.call.tool_name,
                        status: BatchCallStatus::Denied,
                        decision: decision.clone(),
                        inline_output: None,
                        offloaded_result: None,
                        error: Some(reason.clone()),
                    });
                }
                ExecDecision::PromptUser { .. } => {
                    outcomes.push(BatchCallOutcome {
                        call_id: item.call.call_id,
                        tool_name: item.call.tool_name,
                        status: BatchCallStatus::PromptRequired,
                        decision,
                        inline_output: None,
                        offloaded_result: None,
                        error: None,
                    });
                }
                ExecDecision::Allow { .. } => {
                    let res = self
                        .execute_single_approved(&item.call, req.inline_byte_budget)
                        .map_err(|err| OpsError::InvalidBatch(err.to_string()))?;
                    outcomes.push(BatchCallOutcome {
                        call_id: item.call.call_id,
                        tool_name: item.call.tool_name,
                        status: if res.ok {
                            BatchCallStatus::Succeeded
                        } else {
                            BatchCallStatus::Failed
                        },
                        decision,
                        inline_output: Some(res.output_preview),
                        offloaded_result: res.offloaded_handle,
                        error: res.error,
                    });
                }
            }
        }

        Ok(BatchOutcome {
            batch_id: req.batch_id,
            execution_order,
            effective_max_concurrency: req.max_concurrency.max(1),
            outcomes,
        })
    }
}

/// Resolves a relative path strictly inside `root`, rejecting escapes and traversal.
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
    let candidate = Path::new(normalized);
    if candidate.is_absolute() {
        return Err(SomaError::InvalidRequest(format!(
            "absolute path forbidden outside workspace sandbox: {rel}"
        )));
    }
    for comp in candidate.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SomaError::InvalidRequest(format!(
                    "path traversal or drive prefix forbidden: {rel}"
                )));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }

    let canon_root = fs::canonicalize(root)
        .map_err(|err| SomaError::Io(format!("canonicalize workspace root: {err}")))?;
    let joined = canon_root.join(candidate);

    if joined.exists() {
        let canon_target = fs::canonicalize(&joined)
            .map_err(|err| SomaError::Io(format!("canonicalize target path: {err}")))?;
        if !canon_target.starts_with(&canon_root) {
            return Err(SomaError::InvalidRequest(format!(
                "path escapes workspace sandbox: {rel}"
            )));
        }
        return Ok(canon_target);
    }

    if !allow_missing {
        return Err(SomaError::InvalidRequest(format!("path not found: {rel}")));
    }

    // Walk up to the nearest existing ancestor and verify it stays inside canon_root.
    let mut ancestor = joined.as_path();
    while !ancestor.exists() {
        ancestor = ancestor
            .parent()
            .ok_or_else(|| SomaError::InvalidRequest(format!("invalid path: {rel}")))?;
    }
    let canon_ancestor = fs::canonicalize(ancestor)
        .map_err(|err| SomaError::Io(format!("canonicalize parent path: {err}")))?;
    if !canon_ancestor.starts_with(&canon_root) {
        return Err(SomaError::InvalidRequest(format!(
            "path parent escapes workspace sandbox: {rel}"
        )));
    }
    Ok(joined)
}

/// Generates a compact, readable unified diff between `old_text` and `new_text`.
#[must_use]
pub fn build_unified_diff(path: &str, old_text: &str, new_text: &str) -> String {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_changed_end = old_lines.len() - suffix;
    let new_changed_end = new_lines.len() - suffix;
    let ctx = 2usize;
    let hunk_start = prefix.saturating_sub(ctx);
    let old_end = (old_changed_end + ctx).min(old_lines.len());
    let new_end = (new_changed_end + ctx).min(new_lines.len());

    let mut out = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -{},{} +{},{} @@\n",
        hunk_start + 1,
        old_end.saturating_sub(hunk_start),
        hunk_start + 1,
        new_end.saturating_sub(hunk_start)
    );
    for line in &old_lines[hunk_start..prefix] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    for line in old_lines[prefix..old_changed_end].iter().take(120) {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in new_lines[prefix..new_changed_end].iter().take(120) {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[old_changed_end..old_end] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    out.trim_end_matches('\n').to_string()
}

fn build_builtin_tools() -> (BTreeMap<String, LoadedToolSchema>, Vec<ToolDirectoryEntry>) {
    let specs = vec![
        (
            ToolSchema {
                name: "list_files".to_string(),
                description: "List relative file paths inside the sandboxed workspace".to_string(),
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
                description: "Read a UTF-8 file inside the sandboxed workspace".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "search_text".to_string(),
                description: "Search for a text substring inside workspace files".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string" },
                        "path": { "type": "string" },
                        "max_matches": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "search".to_string()],
        ),
        (
            ToolSchema {
                name: "write_file".to_string(),
                description:
                    "Create or overwrite a UTF-8 file inside the workspace (requires approval)"
                        .to_string(),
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
                name: "run_command".to_string(),
                description: "Execute a shell command in the workspace root (requires approval)"
                    .to_string(),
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

fn require_string_arg(args: &Value, key: &str) -> Result<String, SomaError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| SomaError::InvalidRequest(format!("missing string argument '{key}'")))
}

fn exec_list_files(root: &Path, args: &Value) -> Result<String, SomaError> {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_LIST_ENTRIES, |v| {
            (v as usize).clamp(1, DEFAULT_MAX_LIST_ENTRIES)
        });
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let mut out = Vec::new();
    collect_files(&canon_root, &dir, max_entries, &mut out);
    Ok(if out.is_empty() {
        "(empty)".to_string()
    } else {
        out.join("\n")
    })
}

fn collect_files(root: &Path, dir: &Path, limit: usize, out: &mut Vec<String>) {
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
        if path.is_dir() {
            if SKIP_DIRS.contains(&name) {
                continue;
            }
            collect_files(root, &path, limit, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn exec_read_file(root: &Path, args: &Value) -> Result<String, SomaError> {
    let rel = require_string_arg(args, "path")?;
    let target = resolve_safe_path(root, &rel, false)?;
    let text = fs::read_to_string(&target)
        .map_err(|err| SomaError::Io(format!("read '{rel}' failed: {err}")))?;
    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).max(1));
    let end = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    if start.is_none() && end.is_none() {
        return Ok(text);
    }
    let from = start.unwrap_or(1).saturating_sub(1);
    let lines: Vec<&str> = text.lines().collect();
    let to = end.unwrap_or(lines.len()).min(lines.len());
    if from >= to {
        return Ok(String::new());
    }
    Ok(lines[from..to].join("\n"))
}

fn exec_search_text(root: &Path, args: &Value) -> Result<String, SomaError> {
    let query = require_string_arg(args, "query")?;
    if query.is_empty() {
        return Err(SomaError::InvalidRequest(
            "search query must not be empty".to_string(),
        ));
    }
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_matches = args
        .get("max_matches")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_SEARCH_MATCHES, |v| {
            (v as usize).clamp(1, DEFAULT_MAX_SEARCH_MATCHES)
        });
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let mut files = Vec::new();
    if dir.is_file() {
        files.push(
            dir.strip_prefix(&canon_root)
                .unwrap_or(&dir)
                .to_string_lossy()
                .replace('\\', "/"),
        );
    } else {
        collect_files(&canon_root, &dir, 500, &mut files);
    }

    let q_lower = query.to_ascii_lowercase();
    let mut hits = Vec::new();
    for rel_file in files {
        let full = canon_root.join(&rel_file);
        let Ok(content) = fs::read_to_string(&full) else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            if line.to_ascii_lowercase().contains(&q_lower) {
                hits.push(format!("{rel_file}:{}: {line}", idx + 1));
                if hits.len() >= max_matches {
                    return Ok(hits.join("\n"));
                }
            }
        }
    }
    Ok(if hits.is_empty() {
        "(no matches)".to_string()
    } else {
        hits.join("\n")
    })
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

fn exec_run_command(
    root: &Path,
    args: &Value,
) -> Result<(bool, String, Option<String>), SomaError> {
    let command = require_string_arg(args, "command")?;
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_CMD_TIMEOUT_MS)
        .clamp(MIN_CMD_TIMEOUT_MS, MAX_CMD_TIMEOUT_MS);

    let mut child = if cfg!(windows) {
        Command::new("pwsh")
            .args(["-NoProfile", "-Command", &command])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .or_else(|_| {
                Command::new("cmd.exe")
                    .args(["/C", &command])
                    .current_dir(root)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
            })
            .map_err(|err| SomaError::Io(format!("spawn command failed: {err}")))?
    } else {
        Command::new("sh")
            .args(["-c", &command])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| SomaError::Io(format!("spawn command failed: {err}")))?
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || read_bounded_stream(stdout_pipe));
    let stderr_reader = std::thread::spawn(move || read_bounded_stream(stderr_pipe));

    let started = Instant::now();
    let limit = Duration::from_millis(timeout_ms);
    let poll = Duration::from_millis(CMD_POLL_INTERVAL_MS);
    let mut timed_out = false;
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= limit {
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(poll);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(SomaError::Io(format!("wait command failed: {err}")));
            }
        }
    };

    if timed_out {
        let pid = child.id();
        kill_process_tree(pid);
        let _ = child.kill();
        let _ = child.wait();
    }

    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let stderr_bytes = stderr_reader.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);

    let mut text = String::new();
    let (ok, timeout_err) = if timed_out {
        let msg = format!("command timed out after {timeout_ms}ms and was terminated");
        text.push_str(&format!("exit_code=timeout ({timeout_ms}ms)\n"));
        (false, Some(msg))
    } else {
        let status = exit_status.expect("exit_status present when not timed_out");
        let code = status.code().unwrap_or(-1);
        text.push_str(&format!("exit_code={code}\n"));
        (status.success(), None)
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
    Ok((ok, text.trim_end().to_string(), timeout_err))
}

fn read_bounded_stream<R: std::io::Read>(reader: Option<R>) -> Vec<u8> {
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
        let _ = pid;
    }
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}
