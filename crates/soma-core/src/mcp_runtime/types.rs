use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axon_ops_adapter::{LoadedToolSchema, ToolDirectoryEntry};
use uuid::Uuid;

use crate::{ActiveMcpExtensionSpec, ToolSourceDescriptor};

use super::process::McpServerProcess;

/// Default per-request timeout for MCP stdio JSON-RPC calls (15 seconds).
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 15_000;

/// Default timeout for the MCP stdio `initialize` handshake (10 seconds).
pub const DEFAULT_MCP_INIT_TIMEOUT_MS: u64 = 10_000;

/// MCP protocol revisions accepted during `initialize` version negotiation.
pub const SUPPORTED_MCP_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26"];

pub(super) const MIN_MCP_TIMEOUT_MS: u64 = 100;
pub(super) const MAX_MCP_TIMEOUT_MS: u64 = 120_000;
pub(super) const MAX_RPC_LINE_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_STDERR_BYTES: usize = 8 * 1024;
pub(super) const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub(super) const BUILTIN_TOOL_NAMES: &[&str] = &[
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
    "axon_mission",
    "axon_mission_watch",
];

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
pub(super) enum McpProcError {
    Timeout(u64),
    Exited(String),
    InvalidJsonRpc(String),
    RpcError(String),
    Io(String),
}

impl McpProcError {
    pub(super) fn diagnostic(&self) -> String {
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
pub(super) struct RunningMcpExtension {
    pub(super) scope_id: Uuid,
    pub(super) servers: BTreeMap<String, Arc<Mutex<McpServerProcess>>>,
    pub(super) http_servers: BTreeMap<String, Arc<crate::mcp_http::McpHttpClient>>,
    pub(super) tools: Vec<RegisteredMcpTool>,
}

#[derive(Debug, Clone)]
pub(super) struct ExtensionRestartRecord {
    pub(super) crash_count: u32,
    pub(super) last_crash_at: Option<Instant>,
    pub(super) last_diagnostic: Option<String>,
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

    pub(super) fn to_status(&self, ext_id: &str, policy: &McpRestartPolicy) -> McpRestartStatus {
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
pub(super) struct McpRuntimeState {
    pub(super) extensions: BTreeMap<String, RunningMcpExtension>,
    pub(super) tools: BTreeMap<String, RegisteredMcpTool>,
    pub(super) restart_policy: McpRestartPolicy,
    pub(super) restart_states: BTreeMap<String, ExtensionRestartRecord>,
    pub(super) last_specs: BTreeMap<String, ActiveMcpExtensionSpec>,
}
