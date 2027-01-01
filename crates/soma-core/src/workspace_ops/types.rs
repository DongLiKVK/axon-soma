use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use axon_ops_adapter::{
    LoadedToolSchema, ResultHandle, RuleBasedExecutorPolicy, ToolDirectoryEntry,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// Default inline byte budget for `read_file` (48 KiB, line-boundary truncated).
pub const READ_FILE_INLINE_BUDGET: usize = 49_152;
/// Maximum combined inline byte budget for multi-file `read_file(paths=[...])` batches (160 KiB).
pub const MAX_READ_FILE_BATCH_INLINE_BUDGET: usize = 163_840;
/// Default inline byte budget for `run_command`, `search_text`, and `glob_files` (32 KiB).
pub const COMMAND_SEARCH_INLINE_BUDGET: usize = 32_768;
/// Default inline byte budget for all other tools (4 KiB).
pub const DEFAULT_TOOL_INLINE_BUDGET: usize = 4_096;
/// Maximum byte length of compact edited-context echo appended to `edit_file` output.
pub(super) const EDIT_CONTEXT_ECHO_MAX_BYTES: usize = 1_536;
pub(super) const EDIT_CONTEXT_ECHO_LINES: usize = 3;

pub(super) const DEFAULT_MAX_LIST_ENTRIES: usize = 200;
pub(super) const DEFAULT_READ_FILE_MAX_LINES: usize = 1_200;
pub(super) const MAX_READ_FILE_LINES: usize = 2_000;
pub(super) const MAX_READ_FILE_BYTES: usize = 96 * 1024;
pub(super) const DEFAULT_MAX_SEARCH_MATCHES: usize = 100;
pub(super) const DEFAULT_MAX_MATCHES_PER_FILE: usize = 20;
pub(super) const MAX_SEARCH_MATCHES_LIMIT: usize = 500;
pub(super) const MAX_SEARCH_CANDIDATES: usize = 10_000;
pub(super) const MAX_SEARCH_FILES: usize = 20_000;
pub(super) const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const DEFAULT_MAX_SYMBOLS: usize = 200;
pub(super) const MAX_SYMBOLS_LIMIT: usize = 1_000;
pub(super) const BINARY_SNIFF_BYTES: usize = 8 * 1024;
pub const DEFAULT_CMD_TIMEOUT_MS: u64 = 30_000;
pub(super) const MIN_CMD_TIMEOUT_MS: u64 = 100;
pub const MAX_CMD_TIMEOUT_MS: u64 = 120_000;
pub(super) const TURN_DEADLINE_SAFETY_BUFFER_MS: u64 = 5_000;
pub(super) const TURN_DEADLINE_MIN_CLAMP_MS: u64 = 2_000;
pub(super) const MAX_CMD_STREAM_BYTES: usize = 256 * 1024;
pub(super) const CMD_POLL_INTERVAL_MS: u64 = 15;
pub(super) const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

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

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitStatus {
    pub workspace_root: String,
    #[serde(default = "default_true")]
    pub is_git: bool,
    pub branch: String,
    pub head_sha: String,
    pub clean: bool,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub diff_text: String,
    #[serde(default)]
    pub summary: super::diff_parse::DiffSummary,
    #[serde(default)]
    pub parsed_files: Vec<super::diff_parse::ParsedDiffFile>,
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
    pub(super) workspace_root: RwLock<PathBuf>,
    pub(super) policy: RwLock<RuleBasedExecutorPolicy>,
    pub(super) tools: BTreeMap<String, LoadedToolSchema>,
    pub(super) directory: Vec<ToolDirectoryEntry>,
    pub(super) store: RwLock<HashMap<String, String>>,
    pub(super) sandbox_profile: RwLock<crate::sandbox::SandboxProfile>,
    pub(super) sandbox_fail_closed: RwLock<bool>,
    pub(super) managed_sandbox: RwLock<crate::sandbox::ManagedSandboxConfig>,
}
