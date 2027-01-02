//! Stdio MCP JSON-RPC 2.0 client for Axon checked phase execution with runtime schema negotiation.
//!
//! Calls `axon_status` with empty arguments `{}` (verifying `sessionBinding` rootFingerprint/HEAD/
//! writerEnabled without requiring plaintext `repoRoot`) and `axon_job_status` with `{"jobId": ...}`.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::mcp_runtime::{McpCallError, McpRuntime};
use crate::synoe_master::axon_schema::{AxonStatusBinding, verify_axon_status_binding};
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

    /// Queries `axon_status` with EMPTY object `{}` and verifies `sessionBinding`.
    pub fn verify_session_binding(
        &self,
        expected_project: &str,
        expected_root: &Path,
        expected_baseline: &str,
    ) -> Result<AxonStatusBinding, MasterError> {
        let ns = self.discovered.get("axon_status").ok_or_else(|| {
            MasterError::Blocked("axon capability missing: axon_status".to_string())
        })?;
        let out = self
            .runtime
            .call_tool(ns, &json!({}), None)
            .map_err(|e| MasterError::Transport(format!("axon_status failed: {e:?}")))?;
        if !out.ok {
            return Err(MasterError::Blocked(
                out.error
                    .unwrap_or_else(|| "axon_status returned error".to_string()),
            ));
        }
        let val = parse_strict_json(&out.output_text)?;
        verify_axon_status_binding(&val, expected_project, expected_root, expected_baseline)
    }

    /// Submits a mapped `axon_phase` request, distinguishing sync terminal, async accepted, and unknown.
    pub fn submit_phase(&self, mapped_payload: &Value) -> Result<AxonDispatchResult, MasterError> {
        let ns = self.discovered.get("axon_phase").ok_or_else(|| {
            MasterError::Blocked("axon capability missing: axon_phase".to_string())
        })?;
        let out = match self.runtime.call_tool(ns, mapped_payload, None) {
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
            .get("jobId")
            .or_else(|| val.get("job_id"))
            .or_else(|| val.get("job").and_then(|j| j.get("jobId")))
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
            || val
                .get("job")
                .and_then(|j| j.get("status"))
                .and_then(Value::as_str)
                .is_some_and(|s| matches!(s, "completed" | "failed" | "cancelled"))
        {
            return Ok(AxonDispatchResult::SyncTerminal { output: val });
        }
        Ok(AxonDispatchResult::DispatchUnknown {
            diagnostic: "axon_phase response lacked both real jobId and terminal marker".into(),
        })
    }

    /// Polls `axon_job_status` sending camelCase `{"jobId": job_id}`.
    pub fn poll_job_status(&self, job_id: &str) -> Result<Value, MasterError> {
        let ns = self.discovered.get("axon_job_status").ok_or_else(|| {
            MasterError::Blocked("axon capability missing: axon_job_status".to_string())
        })?;
        let out = self
            .runtime
            .call_tool(ns, &json!({ "jobId": job_id }), None)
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
