//! Out-of-process MCP (`mcp.stdio.v1` and `mcp.http.v1`) runtime manager.

mod dispatch;
mod handshake;
mod lifecycle;
mod process;
mod sanitize;
mod types;

pub use lifecycle::McpRuntime;
pub use sanitize::redact_mcp_output;
pub use types::{
    DEFAULT_MCP_INIT_TIMEOUT_MS, DEFAULT_MCP_TIMEOUT_MS, McpCallError, McpCallOutput,
    McpRestartPolicy, McpRestartStatus, SUPPORTED_MCP_PROTOCOL_VERSIONS,
};

pub(crate) use process::kill_process_tree;
pub(crate) use sanitize::{apply_sanitized_env, is_sensitive_env_key};
#[cfg(test)]
pub(crate) use sanitize::{apply_workspace_command_sanitized_env, collect_sanitized_env};
