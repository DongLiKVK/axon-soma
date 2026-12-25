use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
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
use crate::text_match::{GitIgnoreStack, SimpleRegex, build_multi_hunk_unified_diff, glob_matches};

const DEFAULT_INLINE_BUDGET: usize = 4_096;
const DEFAULT_MAX_LIST_ENTRIES: usize = 200;
const DEFAULT_READ_FILE_MAX_LINES: usize = 250;
const MAX_READ_FILE_LINES: usize = 1000;
const MAX_READ_FILE_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_SEARCH_MATCHES: usize = 100;
const MAX_SEARCH_MATCHES_LIMIT: usize = 500;
const MAX_SEARCH_FILES: usize = 20_000;
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const DEFAULT_CMD_TIMEOUT_MS: u64 = 15_000;
const MIN_CMD_TIMEOUT_MS: u64 = 100;
const MAX_CMD_TIMEOUT_MS: u64 = 120_000;
const MAX_CMD_STREAM_BYTES: usize = 256 * 1024;
const CMD_POLL_INTERVAL_MS: u64 = 15;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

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
        })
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
        self.policy.read().evaluate_with_mode(call, mode)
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
            "edit_file" => match exec_edit_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            "write_file" => match exec_write_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            "run_command" => match exec_run_command(&root, &call.arguments, cancel, on_chunk) {
                Ok((cmd_ok, text, cmd_err)) => (cmd_ok, text, None, cmd_err),
                Err(err) => (false, String::new(), None, Some(err.to_string())),
            },
            name @ (
                "delegate_subagent"
                | "subagent_status"
                | "load_skill"
                | "web_fetch"
                | "start_background_command"
                | "background_command_status"
                | "stop_background_command"
            ) => (
                false,
                String::new(),
                None,
                Some(format!("{name} is handled by SessionBridge")),
            ),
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
        self.policy.read().evaluate(call)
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
    build_multi_hunk_unified_diff(path, old_text, new_text, 3)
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
                description: "Search for a literal substring or regex inside workspace files with optional glob filtering and .gitignore support".to_string(),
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
                        "respect_gitignore": { "type": "boolean" },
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
                description: "Apply targeted exact-match string replacement(s) to an existing UTF-8 file inside the workspace (requires approval). Prefer this over write_file for modifying existing files.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "old_str": { "type": "string" },
                        "new_str": { "type": "string" },
                        "replace_all": { "type": "boolean" },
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
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string(), "edit".to_string()],
        ),
        (
            ToolSchema {
                name: "write_file".to_string(),
                description:
                    "Create a new UTF-8 file or overwrite an entire file inside the workspace (requires approval). Prefer edit_file for targeted edits to existing files."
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
                description: "Query the current status, output summary, and worktree metadata of a delegated axon-rs subagent job by job_id.".to_string(),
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
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    if total_lines == 0 {
        return Ok(format!("// {rel} (empty file)"));
    }

    let start_1 = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map_or(1, |v| (v as usize).max(1));
    let requested_end_1 = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize);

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
    root: &Path,
    dir: &Path,
    limit: usize,
    mut gitignore: Option<&mut GitIgnoreStack>,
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
        let is_dir = path.is_dir();
        let Ok(rel_path) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        if is_dir {
            if SKIP_DIRS.contains(&name) {
                continue;
            }
            if let Some(ig) = gitignore.as_deref()
                && ig.is_ignored(&rel, true)
            {
                continue;
            }
            if let Some(ig) = gitignore.as_deref_mut() {
                ig.push_dir(root, &path);
            }
            collect_search_files(root, &path, limit, gitignore.as_deref_mut(), out);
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

    let regex = if is_regex {
        Some(
            SimpleRegex::compile(&query, !case_sensitive).map_err(|err| {
                SomaError::InvalidRequest(format!("invalid search regex '{query}': {err}"))
            })?,
        )
    } else {
        None
    };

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
    } else if respect_gitignore {
        let mut gitignore = GitIgnoreStack::load_for_root(&canon_root);
        if let Ok(rel_dir) = dir.strip_prefix(&canon_root) {
            let mut cur = canon_root.clone();
            for comp in rel_dir.components() {
                cur.push(comp);
                gitignore.push_dir(&canon_root, &cur);
            }
        }
        collect_search_files(
            &canon_root,
            &dir,
            MAX_SEARCH_FILES,
            Some(&mut gitignore),
            &mut files,
        );
    } else {
        collect_search_files(&canon_root, &dir, MAX_SEARCH_FILES, None, &mut files);
    }

    let q_lower = (!is_regex && !case_sensitive).then(|| query.to_ascii_lowercase());
    let mut hits = Vec::new();
    for rel_file in files {
        if let Some(pat) = include_glob
            && !glob_matches(pat, &rel_file)
        {
            continue;
        }
        if let Some(pat) = exclude_glob
            && glob_matches(pat, &rel_file)
        {
            continue;
        }
        let full = canon_root.join(&rel_file);
        let Some(content) = read_searchable_text(&full) else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            let matched = if let Some(re) = &regex {
                re.is_match(line)
            } else if let Some(ql) = &q_lower {
                line.to_ascii_lowercase().contains(ql)
            } else {
                line.contains(&query)
            };
            if matched {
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

struct PreparedEdit {
    rel: String,
    target: PathBuf,
    old_text: String,
    new_text: String,
    edit_count: usize,
}

fn prepare_edit_file(root: &Path, args: &Value) -> Result<PreparedEdit, SomaError> {
    let rel = require_string_arg(args, "path")?;
    let target = resolve_safe_path(root, &rel, false)?;
    if !target.is_file() {
        return Err(SomaError::InvalidRequest(format!(
            "edit_file target is not a file: {rel}"
        )));
    }
    let old_text = fs::read_to_string(&target)
        .map_err(|err| SomaError::Io(format!("read '{rel}' failed: {err}")))?;

    if let Some(edits_val) = args.get("edits").filter(|v| !v.is_null()) {
        let Some(edits_arr) = edits_val.as_array() else {
            return Err(SomaError::InvalidRequest(
                "edit_file 'edits' must be an array".to_string(),
            ));
        };
        if edits_arr.is_empty() {
            return Err(SomaError::InvalidRequest(
                "edit_file 'edits' array must not be empty".to_string(),
            ));
        }

        let mut spans: Vec<(usize, usize, String)> = Vec::with_capacity(edits_arr.len());
        for (idx, item) in edits_arr.iter().enumerate() {
            let old_str = require_string_arg(item, "old_str")
                .map_err(|err| SomaError::InvalidRequest(format!("edits[{idx}]: {err}")))?;
            let new_str = require_string_arg(item, "new_str")
                .map_err(|err| SomaError::InvalidRequest(format!("edits[{idx}]: {err}")))?;
            if old_str.is_empty() {
                return Err(SomaError::InvalidRequest(format!(
                    "edits[{idx}]: 'old_str' must not be empty"
                )));
            }
            let matches: Vec<usize> = old_text.match_indices(&old_str).map(|(i, _)| i).collect();
            match matches.len() {
                0 => {
                    return Err(SomaError::InvalidRequest(format!(
                        "edits[{idx}]: 'old_str' not found in '{rel}'"
                    )));
                }
                1 => {
                    let start = matches[0];
                    spans.push((start, start + old_str.len(), new_str));
                }
                count => {
                    return Err(SomaError::InvalidRequest(format!(
                        "edits[{idx}]: 'old_str' matched {count} times in '{rel}'; batch edits must match uniquely"
                    )));
                }
            }
        }

        spans.sort_by_key(|(start, _, _)| *start);
        for pair in spans.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(SomaError::InvalidRequest(format!(
                    "overlapping edit ranges in '{rel}' at bytes {}..{} and {}..{}",
                    pair[0].0, pair[0].1, pair[1].0, pair[1].1
                )));
            }
        }

        let mut new_text = old_text.clone();
        for (start, end, replacement) in spans.iter().rev() {
            new_text.replace_range(*start..*end, replacement);
        }

        return Ok(PreparedEdit {
            rel,
            target,
            old_text,
            new_text,
            edit_count: spans.len(),
        });
    }

    let old_str = require_string_arg(args, "old_str")?;
    let new_str = require_string_arg(args, "new_str")?;
    if old_str.is_empty() {
        return Err(SomaError::InvalidRequest(
            "edit_file 'old_str' must not be empty".to_string(),
        ));
    }
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let match_count = old_text.match_indices(&old_str).count();
    if match_count == 0 {
        return Err(SomaError::InvalidRequest(format!(
            "'old_str' not found in '{rel}'"
        )));
    }
    if match_count > 1 && !replace_all {
        return Err(SomaError::InvalidRequest(format!(
            "'old_str' matched {match_count} times in '{rel}'; provide more context or set replace_all=true"
        )));
    }

    let (new_text, edit_count) = if replace_all {
        (old_text.replace(&old_str, &new_str), match_count)
    } else {
        (old_text.replacen(&old_str, &new_str, 1), 1)
    };

    Ok(PreparedEdit {
        rel,
        target,
        old_text,
        new_text,
        edit_count,
    })
}

fn exec_edit_file(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    let prepared = prepare_edit_file(root, args)?;
    fs::write(&prepared.target, prepared.new_text.as_bytes())
        .map_err(|err| SomaError::Io(format!("write '{}' failed: {err}", prepared.rel)))?;
    let diff =
        build_multi_hunk_unified_diff(&prepared.rel, &prepared.old_text, &prepared.new_text, 3);
    let summary = format!(
        "Applied {} edit(s) to {}",
        prepared.edit_count, prepared.rel
    );
    Ok((summary, diff))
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

fn spawn_sanitized_shell_command(
    root: &Path,
    command: &str,
) -> Result<std::process::Child, SomaError> {
    if cfg!(windows) {
        let mut pwsh = Command::new("pwsh");
        pwsh.args(["-NoProfile", "-Command", command])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::mcp_runtime::apply_workspace_command_sanitized_env(&mut pwsh);

        pwsh.spawn()
            .or_else(|_| {
                let mut cmd = Command::new("cmd.exe");
                cmd.args(["/C", command])
                    .current_dir(root)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                crate::mcp_runtime::apply_workspace_command_sanitized_env(&mut cmd);
                cmd.spawn()
            })
            .map_err(|err| SomaError::Io(format!("spawn command failed: {err}")))
    } else {
        let mut sh = Command::new("sh");
        sh.args(["-c", command])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::mcp_runtime::apply_workspace_command_sanitized_env(&mut sh);
        sh.spawn()
            .map_err(|err| SomaError::Io(format!("spawn command failed: {err}")))
    }
}

fn exec_run_command(
    root: &Path,
    args: &Value,
    cancel: Option<&axon_gateway::CancelToken>,
    on_chunk: Option<&CommandChunkFn>,
) -> Result<(bool, String, Option<String>), SomaError> {
    enum RunOutcome {
        Exited(std::process::ExitStatus),
        TimedOut,
        Cancelled,
        WaitFailed(SomaError),
    }

    let command = require_string_arg(args, "command")?;
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_CMD_TIMEOUT_MS)
        .clamp(MIN_CMD_TIMEOUT_MS, MAX_CMD_TIMEOUT_MS);

    let mut child = spawn_sanitized_shell_command(root, &command)?;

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
    Ok((ok, text.trim_end().to_string(), err_msg))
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
