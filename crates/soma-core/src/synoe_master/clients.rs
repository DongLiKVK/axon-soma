//! Out-of-process stdio MCP client (`GovernanceMcpClient`) reusing `crate::mcp_runtime::McpRuntime`.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::ExtensionMcpServerV1;
use crate::mcp_runtime::{McpCallError, McpRuntime};
pub use crate::synoe_master::axon_client::{AxonDispatchResult, AxonPhaseClient};
use crate::synoe_master::registry::ServiceEndpointConfig;
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{MasterError, RunBinding};

const GOVERNANCE_CAPABILITIES: &[&str] = &[
    "synoe_status",
    "synoe_context",
    "synoe_trace",
    "synoe_watch",
    "synoe_review",
    "synoe_submit",
    "claim",
    "observe",
    "inbox_since",
];

/// Stdio MCP JSON-RPC 2.0 client for Governance tools with explicit capability discovery.
#[derive(Debug)]
pub struct GovernanceMcpClient {
    runtime: McpRuntime,
    ext_id: String,
    discovered: BTreeMap<String, String>,
}

impl GovernanceMcpClient {
    /// Connects to a host-trusted Governance stdio MCP server and discovers tool capabilities.
    pub fn connect(cfg: &ServiceEndpointConfig) -> Result<Self, MasterError> {
        let runtime = McpRuntime::new();
        let ext_id = "synoe_gov".to_string();
        runtime
            .start_extension(
                &ext_id,
                Uuid::new_v4(),
                &cfg.work_dir,
                vec![to_ext_server(cfg)],
                vec![],
            )
            .map_err(|e| MasterError::Transport(format!("governance MCP start failed: {e}")))?;
        let discovered = discover_remote_tools(&runtime, &ext_id, &cfg.name);
        Ok(Self {
            runtime,
            ext_id,
            discovered,
        })
    }

    /// Returns Governance tools missing from `tools/list` discovery.
    #[must_use]
    pub fn missing_capabilities(&self) -> Vec<String> {
        missing_caps(GOVERNANCE_CAPABILITIES, &self.discovered)
    }

    /// Calls a discovered Governance MCP tool and strictly parses the JSON text payload.
    pub fn call_tool(&self, tool_name: &str, args: Value) -> Result<Value, MasterError> {
        let ns = self.discovered.get(tool_name).ok_or_else(|| {
            MasterError::Blocked(format!("governance capability missing: {tool_name}"))
        })?;
        let out = self
            .runtime
            .call_tool(ns, &args, None)
            .map_err(|err| match err {
                McpCallError::NotFound(n) => {
                    MasterError::Blocked(format!("governance tool unavailable: {n}"))
                }
                McpCallError::Degraded { diagnostic, .. } => MasterError::Transport(diagnostic),
            })?;
        if !out.ok {
            return Err(MasterError::Blocked(out.error.unwrap_or_else(|| {
                format!("governance tool '{tool_name}' failed")
            })));
        }
        parse_strict_json(&out.output_text)
    }

    /// Calls read-only `synoe_status`.
    pub fn status(&self, project: &str) -> Result<Value, MasterError> {
        self.call_tool("synoe_status", json!({ "project": project }))
    }

    /// Calls read-only `synoe_context`.
    pub fn context(&self, project: &str, run_id: &str) -> Result<Value, MasterError> {
        self.call_tool(
            "synoe_context",
            json!({ "project": project, "run_id": run_id }),
        )
    }

    /// Calls read-only `synoe_trace`.
    pub fn trace(&self, project: &str, run_id: &str) -> Result<Value, MasterError> {
        self.call_tool(
            "synoe_trace",
            json!({ "project": project, "run_id": run_id }),
        )
    }

    /// Calls read-only `synoe_watch`.
    pub fn watch(
        &self,
        project: &str,
        run_id: &str,
        after_seq: u64,
        limit: u64,
    ) -> Result<Value, MasterError> {
        self.call_tool(
            "synoe_watch",
            json!({
                "project": project,
                "run_id": run_id,
                "after_seq": after_seq,
                "limit": limit.clamp(1, 50),
                "wait_seconds": 0,
            }),
        )
    }

    /// Calls read-only `synoe_review`.
    pub fn review(&self, project: &str, digest: &str) -> Result<Value, MasterError> {
        self.call_tool(
            "synoe_review",
            json!({ "project": project, "digest": digest }),
        )
    }

    /// Calls controlled `synoe_submit` (`preview` or `commit`).
    pub fn synoe_submit(&self, payload: Value) -> Result<Value, MasterError> {
        self.call_tool("synoe_submit", payload)
    }

    /// Calls local `claim` handoff operation.
    pub fn claim(
        &self,
        request_sha256: &str,
        owner_id: &str,
        policy_ref: &str,
    ) -> Result<Value, MasterError> {
        self.call_tool(
            "claim",
            json!({
                "op": "claim",
                "input": { "request_sha256": request_sha256, "owner_id": owner_id, "policy_ref": policy_ref }
            }),
        )
    }

    /// Calls local `observe` with minimal redacted reference (never raw private `job_id`).
    pub fn observe(
        &self,
        binding: &RunBinding,
        claim_ref: &str,
        event_id: &str,
        source_seq: u64,
        observation_ref: &str,
    ) -> Result<Value, MasterError> {
        self.call_tool(
            "observe",
            json!({
                "op": "observe",
                "binding": binding,
                "input": {
                    "claim_ref": claim_ref,
                    "event_id": event_id,
                    "source_seq": source_seq,
                    "observation_ref": observation_ref,
                }
            }),
        )
    }

    /// Calls discovery-only `inbox_since` (bounded page size 1..=50).
    pub fn inbox_since(&self, after_cursor: u64, limit: u64) -> Result<Value, MasterError> {
        self.call_tool(
            "inbox_since",
            json!({ "op": "inbox_since", "input": { "after_cursor": after_cursor, "limit": limit.clamp(1, 50) } }),
        )
    }

    /// Shuts down the Governance stdio MCP subprocess cleanly.
    pub fn shutdown(&self) {
        self.runtime.shutdown_extension(&self.ext_id);
    }
}

pub(super) fn to_ext_server(cfg: &ServiceEndpointConfig) -> ExtensionMcpServerV1 {
    ExtensionMcpServerV1 {
        name: cfg.name.clone(),
        command: cfg.command.clone(),
        args: cfg.args.clone(),
        env_keys: cfg.env_keys.clone(),
        read_only_hint: cfg.read_only_hint,
        timeout_ms: cfg.timeout_ms,
    }
}

pub(super) fn discover_remote_tools(
    runtime: &McpRuntime,
    ext_id: &str,
    server_name: &str,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let prefix = format!("ext.{ext_id}.{server_name}.");
    if let Some(snap) = runtime.runtime_snapshots().get(ext_id) {
        for ns in &snap.tools {
            if let Some(remote) = ns.strip_prefix(&prefix) {
                out.insert(remote.to_string(), ns.clone());
            }
        }
    }
    out
}

pub(super) fn missing_caps(
    required: &[&str],
    discovered: &BTreeMap<String, String>,
) -> Vec<String> {
    required
        .iter()
        .filter(|name| !discovered.contains_key(**name))
        .map(|s| (*s).to_string())
        .collect()
}
