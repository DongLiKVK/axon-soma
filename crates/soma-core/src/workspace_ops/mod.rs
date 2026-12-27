//! Sandboxed local workspace operations implementing all `axon-ops-adapter` traits.

mod adapter_traits;
mod command_env;
mod command_exec;
mod diff_parse;
mod dispatch;
mod file_edit;
mod file_read;
mod git_ops;
mod listing;
mod path_guard;
mod policy;
mod search;
mod symbols;
mod tool_catalog;
mod tool_schemas_advanced;
mod tool_schemas_core;
mod tool_schemas_workflow;
mod truncation;
mod types;

#[cfg(test)]
mod tests;

pub use diff_parse::{
    DiffSummary, ParsedDiffFile, ParsedDiffHunk, ParsedDiffLine, parse_unified_diff,
};
pub use listing::{WorkspaceFileItem, WorkspaceFilesResponse, collect_workspace_files};
pub(crate) use path_guard::normalize_workspace_rel_for_policy;
pub use path_guard::{build_unified_diff, resolve_safe_path};
pub use tool_catalog::{MINIMAL_CORE_TOOLS, PROGRESSIVE_CORE_TOOLS, SLIM_PROGRESSIVE_CORE_TOOLS};
pub(crate) use tool_catalog::{score_tool_directory_entry, tokenize_tool_query};
pub use truncation::{
    effective_command_timeout_ms, inline_budget_for_call, inline_budget_for_tool,
    truncate_head_tail, truncate_on_line_boundary,
};
pub use types::{
    ApplyWorktreeRequest, COMMAND_SEARCH_INLINE_BUDGET, CommandChunkFn, DEFAULT_CMD_TIMEOUT_MS,
    DEFAULT_TOOL_INLINE_BUDGET, GitCommitRequest, LocalWorkspaceOps, MAX_CMD_TIMEOUT_MS,
    MAX_READ_FILE_BATCH_INLINE_BUDGET, PrDraftRequest, PrDraftResponse, READ_FILE_INLINE_BUDGET,
    ToolExecutionOutput, WorkspaceActionResponse, WorkspaceGitStatus,
};
