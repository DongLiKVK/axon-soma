use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use axon_ops_adapter::{LoadedToolSchema, ToolDirectoryEntry};
use axon_protocol::ToolSchema;
use serde_json::{Value, json};

use crate::{
    ActiveMcpExtensionSpec, McpExtensionRuntimeSnapshot, McpRuntimeStatus, ToolSourceDescriptor,
};

use super::handshake::start_extension_servers;
use super::lifecycle::McpRuntime;
use super::process::terminate_extension_servers;
use super::sanitize::redact_mcp_output;
use super::types::{McpCallError, McpCallOutput, McpProcError, RegisteredMcpTool};

impl McpRuntime {
    /// Reconciles live MCP subprocesses against the desired set of active extensions.
    ///
    /// Returns `(extension_id, diagnostic)` pairs for extensions that failed startup/handshake
    /// and were isolated and torn down atomically.
    pub(crate) fn reconcile(&self, desired: &[ActiveMcpExtensionSpec]) -> Vec<(String, String)> {
        let desired_map: BTreeMap<&str, &ActiveMcpExtensionSpec> = desired
            .iter()
            .map(|spec| (spec.extension_id.as_str(), spec))
            .collect();

        // Phase 1: remove extensions no longer desired or whose scope_id changed.
        let mut removed_exts = Vec::new();
        let mut to_start = Vec::new();
        let mut existing_tool_names = HashSet::new();
        {
            let mut state = self.state.write();
            let stale_ids: Vec<String> = state
                .extensions
                .iter()
                .filter_map(|(id, running)| match desired_map.get(id.as_str()) {
                    Some(spec) if spec.scope_id == running.scope_id => None,
                    _ => Some(id.clone()),
                })
                .collect();

            for id in stale_ids {
                if let Some(ext) = state.extensions.remove(&id) {
                    for tool in &ext.tools {
                        state.tools.remove(&tool.entry.name);
                    }
                    removed_exts.push(ext);
                }
                if !desired_map.contains_key(id.as_str()) {
                    state.last_specs.remove(&id);
                }
            }

            for tool_name in state.tools.keys() {
                existing_tool_names.insert(tool_name.clone());
            }

            for spec in desired {
                state
                    .last_specs
                    .insert(spec.extension_id.clone(), spec.clone());
                if !state.extensions.contains_key(&spec.extension_id) {
                    to_start.push(spec.clone());
                }
            }
        }

        // Terminate removed subprocess trees outside any outer lock.
        for ext in removed_exts {
            terminate_extension_servers(ext);
        }

        // Phase 2: start newly active extensions outside the runtime lock.
        let mut failures = Vec::new();
        for spec in to_start {
            match start_extension_servers(&spec) {
                Ok(running) => {
                    let mut state = self.state.write();
                    let conflict = running.tools.iter().find_map(|tool| {
                        let name = &tool.entry.name;
                        if state.tools.contains_key(name) || existing_tool_names.contains(name) {
                            Some(name.clone())
                        } else {
                            None
                        }
                    });
                    if let Some(conflict_name) = conflict {
                        drop(state);
                        terminate_extension_servers(running);
                        let diag = format!("MCP tool name conflict: '{conflict_name}'");
                        self.record_crash(&spec.extension_id, &diag);
                        failures.push((spec.extension_id, diag));
                    } else {
                        for tool in &running.tools {
                            existing_tool_names.insert(tool.entry.name.clone());
                            state.tools.insert(tool.entry.name.clone(), tool.clone());
                        }
                        state.extensions.insert(spec.extension_id.clone(), running);
                        state.restart_states.remove(&spec.extension_id);
                    }
                }
                Err(diag) => {
                    self.record_crash(&spec.extension_id, &diag);
                    failures.push((spec.extension_id, diag));
                }
            }
        }

        failures
    }

    /// Calls an external MCP tool by namespaced name (`ext.<ext_id>.<server>.<tool>`).
    ///
    /// Transport errors, timeouts, crashes, or invalid JSON-RPC frames immediately terminate
    /// the owning extension's process tree and remove all of its registered tools.
    pub fn call_tool(
        &self,
        namespaced_tool: &str,
        arguments: &Value,
        timeout_override_ms: Option<u64>,
    ) -> Result<McpCallOutput, McpCallError> {
        let (ext_id, remote_tool_name, proc_arc) = {
            let state = self.state.read();
            let tool = state
                .tools
                .get(namespaced_tool)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            let ext = state
                .extensions
                .get(&tool.extension_id)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            let proc_arc = ext
                .servers
                .get(&tool.server_name)
                .cloned()
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            (
                tool.extension_id.clone(),
                tool.remote_tool_name.clone(),
                proc_arc,
            )
        };

        let started = Instant::now();
        let rpc_res = {
            let mut proc = proc_arc.lock().unwrap_or_else(|e| e.into_inner());
            proc.send_request(
                "tools/call",
                json!({
                    "name": remote_tool_name,
                    "arguments": arguments,
                }),
                timeout_override_ms,
            )
        };
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        match rpc_res {
            Ok(result) => {
                let is_error = result
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let raw_text = extract_mcp_result_text(&result);
                let redacted = redact_mcp_output(&raw_text);
                Ok(McpCallOutput {
                    ok: !is_error,
                    output_text: redacted.clone(),
                    error: is_error.then_some(redacted),
                    duration_ms,
                })
            }
            Err(McpProcError::RpcError(msg)) => {
                let redacted = redact_mcp_output(&msg);
                Ok(McpCallOutput {
                    ok: false,
                    output_text: String::new(),
                    error: Some(redacted),
                    duration_ms,
                })
            }
            Err(fatal) => {
                let diagnostic = fatal.diagnostic();
                self.shutdown_extension(&ext_id);
                self.record_crash(&ext_id, &diagnostic);
                Err(McpCallError::Degraded {
                    extension_id: ext_id,
                    diagnostic,
                })
            }
        }
    }

    /// Async tool dispatcher handling both `mcp.stdio.v1` and `mcp.http.v1` extension tools.
    pub async fn call_tool_async(
        &self,
        namespaced_tool: &str,
        arguments: &Value,
        timeout_override_ms: Option<u64>,
    ) -> Result<McpCallOutput, McpCallError> {
        let http_target = {
            let state = self.state.read();
            let tool = state
                .tools
                .get(namespaced_tool)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            let ext = state
                .extensions
                .get(&tool.extension_id)
                .ok_or_else(|| McpCallError::NotFound(namespaced_tool.to_string()))?;
            ext.http_servers
                .get(&tool.server_name)
                .cloned()
                .map(|c| (tool.extension_id.clone(), tool.remote_tool_name.clone(), c))
        };
        if let Some((ext_id, remote_tool_name, client)) = http_target {
            match client.call_tool(&remote_tool_name, arguments.clone()).await {
                Ok(mut out) => {
                    out.output_text = redact_mcp_output(&out.output_text);
                    out.error = out.error.map(|e| redact_mcp_output(&e));
                    return Ok(out);
                }
                Err(McpCallError::Degraded { diagnostic, .. }) => {
                    self.shutdown_extension(&ext_id);
                    return Err(McpCallError::Degraded {
                        extension_id: ext_id,
                        diagnostic,
                    });
                }
                Err(err) => return Err(err),
            }
        }
        self.call_tool(namespaced_tool, arguments, timeout_override_ms)
    }

    pub(crate) fn runtime_snapshots(&self) -> BTreeMap<String, McpExtensionRuntimeSnapshot> {
        let state = self.state.read();
        state
            .extensions
            .iter()
            .map(|(ext_id, ext)| {
                let mut tools: Vec<String> =
                    ext.tools.iter().map(|t| t.entry.name.clone()).collect();
                tools.sort();
                (
                    ext_id.clone(),
                    McpExtensionRuntimeSnapshot {
                        status: McpRuntimeStatus::Running,
                        tools,
                        diagnostic: None,
                    },
                )
            })
            .collect()
    }

    pub(crate) fn lookup_tool(&self, namespaced_tool: &str) -> Option<RegisteredMcpTool> {
        self.state.read().tools.get(namespaced_tool).cloned()
    }

    pub(crate) fn all_schemas(&self) -> Vec<ToolSchema> {
        self.state
            .read()
            .tools
            .values()
            .map(|t| t.loaded.schema.clone())
            .collect()
    }

    pub(crate) fn list_directory(&self) -> Vec<ToolDirectoryEntry> {
        self.state
            .read()
            .tools
            .values()
            .map(|t| t.entry.clone())
            .collect()
    }

    pub(crate) fn tool_sources(&self) -> Vec<ToolSourceDescriptor> {
        self.state
            .read()
            .tools
            .values()
            .map(RegisteredMcpTool::source_descriptor)
            .collect()
    }

    pub(crate) fn load_schema(&self, name: &str) -> Option<LoadedToolSchema> {
        self.state.read().tools.get(name).map(|t| t.loaded.clone())
    }
}

fn extract_mcp_result_text(result: &Value) -> String {
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_string());
            } else {
                parts.push(item.to_string());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
}
