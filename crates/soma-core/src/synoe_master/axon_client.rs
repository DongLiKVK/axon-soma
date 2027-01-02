//! Stdio MCP JSON-RPC 2.0 client for Axon checked phase execution with runtime schema negotiation.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::mcp_runtime::{McpCallError, McpRuntime};
use crate::synoe_master::clients::{discover_remote_tools, missing_caps, to_ext_server};
use crate::synoe_master::registry::ServiceEndpointConfig;
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::MasterError;

const AXON_CAPABILITIES: &[&str] = &["axon_phase", "axon_job_status", "axon_status"];

/// Outcome of dispatching a single `axon_phase` request.
#[derive(Debug, Clone, PartialEq)]
pub enum AxonDispatchResult {
    SyncTerminal { output: Value },
    AsyncAccepted { job_id: String, receipt: Value },
    DispatchUnknown { diagnostic: String },
}

/// Stdio MCP JSON-RPC 2.0 client for Axon checked phase execution with runtime schema negotiation.
#[derive(Debug)]
pub struct AxonPhaseClient {
    runtime: McpRuntime,
    ext_id: String,
    discovered: BTreeMap<String, String>,
    schemas: BTreeMap<String, Value>,
}

impl AxonPhaseClient {
    /// Connects to a host-trusted Axon stdio MCP server and caches tool schemas.
    pub fn connect(cfg: &ServiceEndpointConfig) -> Result<Self, MasterError> {
        let runtime = McpRuntime::new();
        let ext_id = "synoe_axon".to_string();
        runtime
            .start_extension(
                &ext_id,
                Uuid::new_v4(),
                &cfg.work_dir,
                vec![to_ext_server(cfg)],
                vec![],
            )
            .map_err(|e| MasterError::Transport(format!("axon MCP start failed: {e}")))?;
        let discovered = discover_remote_tools(&runtime, &ext_id, &cfg.name);
        let mut schemas = BTreeMap::new();
        for (remote, ns) in &discovered {
            if let Some(loaded) = runtime.load_schema(ns) {
                schemas.insert(remote.clone(), loaded.schema.input_schema);
            }
        }
        Ok(Self {
            runtime,
            ext_id,
            discovered,
            schemas,
        })
    }

    /// Returns Axon tools missing from runtime capability negotiation.
    #[must_use]
    pub fn missing_capabilities(&self) -> Vec<String> {
        missing_caps(AXON_CAPABILITIES, &self.discovered)
    }

    /// Returns negotiated input schema for a discovered Axon tool.
    #[must_use]
    pub fn tool_schema(&self, tool_name: &str) -> Option<&Value> {
        self.schemas.get(tool_name)
    }

    /// Verifies explicit single-repository root binding via `axon_status`.
    pub fn verify_single_repo_binding(
        &self,
        project: &str,
        expected_root: &Path,
    ) -> Result<(), MasterError> {
        let ns = self.discovered.get("axon_status").ok_or_else(|| {
            MasterError::Blocked("axon capability missing: axon_status".to_string())
        })?;
        let out = self
            .runtime
            .call_tool(ns, &json!({ "project": project }), None)
            .map_err(|e| MasterError::Transport(format!("axon_status failed: {e:?}")))?;
        if !out.ok {
            return Err(MasterError::Blocked(
                out.error
                    .unwrap_or_else(|| "axon_status returned error".to_string()),
            ));
        }
        let val = parse_strict_json(&out.output_text)?;
        let authorized = val.get("repoAuthorized").and_then(Value::as_bool) == Some(true);
        let reported_root = val.get("repoRoot").and_then(Value::as_str).unwrap_or("");
        if !authorized
            || reported_root.is_empty()
            || normalize_path(Path::new(reported_root)) != normalize_path(expected_root)
        {
            return Err(MasterError::Unauthorized(format!(
                "axon single-repo binding rejected for '{project}': authorized={authorized}, reported_root='{reported_root}'"
            )));
        }
        Ok(())
    }

    /// Submits a validated `axon_phase` request, distinguishing sync terminal, async accepted, and unknown.
    pub fn submit_phase(
        &self,
        validated_intent: &Value,
    ) -> Result<AxonDispatchResult, MasterError> {
        let ns = self.discovered.get("axon_phase").ok_or_else(|| {
            MasterError::Blocked("axon capability missing: axon_phase".to_string())
        })?;
        let out = match self.runtime.call_tool(ns, validated_intent, None) {
            Ok(v) => v,
            Err(McpCallError::Degraded { diagnostic, .. }) => {
                return Ok(AxonDispatchResult::DispatchUnknown { diagnostic });
            }
            Err(McpCallError::NotFound(n)) => {
                return Err(MasterError::Blocked(format!("axon tool unavailable: {n}")));
            }
        };
        if !out.ok {
            return Err(MasterError::Blocked(
                out.error
                    .unwrap_or_else(|| "axon_phase rejected".to_string()),
            ));
        }
        let Ok(val) = parse_strict_json(&out.output_text) else {
            return Ok(AxonDispatchResult::DispatchUnknown {
                diagnostic: "unparseable axon_phase receipt".to_string(),
            });
        };
        if let Some(job_id) = val
            .get("job_id")
            .or_else(|| val.get("jobId"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Ok(AxonDispatchResult::AsyncAccepted {
                job_id: job_id.to_string(),
                receipt: val,
            });
        }
        if val.get("terminal").and_then(Value::as_bool) == Some(true)
            || val.get("status").and_then(Value::as_str) == Some("terminal")
        {
            return Ok(AxonDispatchResult::SyncTerminal { output: val });
        }
        Ok(AxonDispatchResult::DispatchUnknown {
            diagnostic: "axon_phase response lacked both real job_id and terminal marker"
                .to_string(),
        })
    }

    /// Polls `axon_job_status` for an accepted asynchronous job.
    pub fn poll_job_status(&self, job_id: &str) -> Result<Value, MasterError> {
        let ns = self.discovered.get("axon_job_status").ok_or_else(|| {
            MasterError::Blocked("axon capability missing: axon_job_status".to_string())
        })?;
        let out = self
            .runtime
            .call_tool(ns, &json!({ "job_id": job_id }), None)
            .map_err(|e| {
                MasterError::Transport(format!("axon_job_status transport error: {e:?}"))
            })?;
        if !out.ok {
            return Err(MasterError::Transport(
                out.error.unwrap_or_else(|| "axon_job_status failed".into()),
            ));
        }
        parse_strict_json(&out.output_text)
    }

    /// Shuts down the Axon stdio MCP subprocess cleanly.
    pub fn shutdown(&self) {
        self.runtime.shutdown_extension(&self.ext_id);
    }
}

fn normalize_path(path: &Path) -> String {
    let norm = path.to_string_lossy().replace('\\', "/");
    let trimmed = norm.trim_end_matches('/');
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}
