use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axon_gateway::CancelToken;
use axon_live_cut::{IngressPolicy, offload_tool_output};
use axon_observability::{SpineDecisionKind, SpineDecisionRecord};
use axon_ops_adapter::{
    CapabilityProbe, ExecutorPolicy, LoadedToolSchema, OpsCapabilities, OpsError, ResultHandle,
    ResultStore, SchemaLoader, ToolDirectory, ToolDirectoryEntry,
};
use axon_protocol::{ExecDecision, ToolAccessMode, ToolCallRequest, ToolCallResult};
use axon_session::RolloutEvent;
use tokio::sync::broadcast;
use uuid::Uuid;

use super::approvals::PreparedToolCall;
use super::session_ops::validate_session_id;
use super::{ActiveSession, DEFAULT_INLINE_TOOL_BUDGET, SessionBridge};
use crate::{
    BridgeEvent, HookEventV1, InvokeToolRequest, InvokeToolResponse, LocalWorkspaceOps,
    McpCallError, McpRuntime, SomaError, ToolExecutionOutput, ToolSourceDescriptor, ToolsOverview,
    WorkspaceCheckpointStore, WorkspaceConfigView,
};

impl SessionBridge {
    /// Returns the built-in and active MCP extension tool directory plus sandboxed workspace root.
    pub fn tools_overview(&self) -> Result<ToolsOverview, SomaError> {
        let builtin = self
            .ops
            .list_directory()
            .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
        let mut tool_sources: Vec<ToolSourceDescriptor> = builtin
            .iter()
            .map(|entry| ToolSourceDescriptor {
                tool_name: entry.name.clone(),
                source_kind: "builtin".to_string(),
                extension_id: None,
                server_name: None,
                remote_tool_name: None,
            })
            .collect();
        let mcp_tools = self.mcp.list_directory();
        tool_sources.extend(self.mcp.tool_sources());

        let mut tools = builtin;
        tools.extend(mcp_tools);
        Ok(ToolsOverview {
            workspace_root: self.ops.workspace_root().display().to_string(),
            tools,
            tool_sources,
        })
    }

    /// Returns the active sandboxed workspace root.
    #[must_use]
    pub fn workspace_view(&self) -> WorkspaceConfigView {
        WorkspaceConfigView {
            workspace_root: self.ops.workspace_root().display().to_string(),
        }
    }

    /// Updates the sandboxed workspace root directory.
    pub fn set_workspace_root(&self, path: PathBuf) -> Result<WorkspaceConfigView, SomaError> {
        let canonical = self.ops.set_workspace_root(path)?;
        Ok(WorkspaceConfigView {
            workspace_root: canonical.display().to_string(),
        })
    }

    /// Invokes a built-in or active MCP extension tool through the policy gate.
    pub fn invoke_tool(
        &self,
        session_id: &str,
        req: InvokeToolRequest,
    ) -> Result<InvokeToolResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let access_mode = self.lookup_tool_access_mode(&req.tool_name)?;
        let call = ToolCallRequest {
            call_id: format!("call_{}", Uuid::new_v4().simple()),
            tool_name: req.tool_name,
            arguments: req.arguments,
            access_mode,
            timeout_ms: None,
        };
        let turn_index = {
            let sessions = self.sessions.read();
            sessions
                .get(session_id)
                .map_or(1, ActiveSession::turn_count)
        };
        self.process_tool_call(session_id, turn_index, call, req.timestamp_ms)
    }

    /// Async wrapper executing built-in or MCP tool calls off the Tokio worker thread.
    pub async fn invoke_tool_async(
        &self,
        session_id: &str,
        req: InvokeToolRequest,
    ) -> Result<InvokeToolResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let access_mode = self.lookup_tool_access_mode(&req.tool_name)?;
        let call = ToolCallRequest {
            call_id: format!("call_{}", Uuid::new_v4().simple()),
            tool_name: req.tool_name,
            arguments: req.arguments,
            access_mode,
            timeout_ms: None,
        };
        let turn_index = {
            let sessions = self.sessions.read();
            sessions
                .get(session_id)
                .map_or(1, ActiveSession::turn_count)
        };
        self.process_tool_call_async(session_id, turn_index, call, false, req.timestamp_ms)
            .await
    }

    pub(super) fn lookup_tool_access_mode(
        &self,
        tool_name: &str,
    ) -> Result<ToolAccessMode, SomaError> {
        if let Ok(mode) = self.ops.lookup_access_mode(tool_name) {
            return Ok(mode);
        }
        if let Some(mcp_tool) = self.mcp.lookup_tool(tool_name) {
            return Ok(mcp_tool.loaded.schema.access_mode);
        }
        Err(SomaError::InvalidRequest(format!(
            "unknown tool: {tool_name}"
        )))
    }

    pub(super) fn process_tool_call(
        &self,
        session_id: &str,
        turn_index: u64,
        call: ToolCallRequest,
        timestamp_ms: u64,
    ) -> Result<InvokeToolResponse, SomaError> {
        match self.prepare_tool_call(session_id, turn_index, call, false, timestamp_ms)? {
            PreparedToolCall::Pending(resp) => Ok(*resp),
            PreparedToolCall::Execute(call) => {
                if let Some(exec_res) =
                    self.execute_session_builtin_tool(session_id, &call, timestamp_ms)
                {
                    let exec = exec_res?;
                    return self.record_tool_execution(
                        session_id,
                        turn_index,
                        &call,
                        exec,
                        timestamp_ms,
                    );
                }
                let (exec, degraded) = execute_tool_call_blocking_with_hooks(
                    self.ops.as_ref(),
                    self.mcp.as_ref(),
                    &call,
                    DEFAULT_INLINE_TOOL_BUDGET,
                    None,
                    Some(&self.events),
                    Some(session_id),
                )?;
                if let Some((ext_id, diag)) = degraded {
                    self.handle_mcp_degraded(&ext_id, diag);
                }
                self.record_tool_execution(session_id, turn_index, &call, exec, timestamp_ms)
            }
        }
    }

    pub(super) async fn process_tool_call_async(
        &self,
        session_id: &str,
        turn_index: u64,
        call: ToolCallRequest,
        origin_from_llm: bool,
        timestamp_ms: u64,
    ) -> Result<InvokeToolResponse, SomaError> {
        match self.prepare_tool_call(session_id, turn_index, call, origin_from_llm, timestamp_ms)? {
            PreparedToolCall::Pending(resp) => Ok(*resp),
            PreparedToolCall::Execute(call) => {
                self.execute_and_record_tool_async(session_id, turn_index, call, timestamp_ms, None)
                    .await
            }
        }
    }

    pub(super) async fn execute_and_record_tool_async(
        &self,
        session_id: &str,
        turn_index: u64,
        call: ToolCallRequest,
        timestamp_ms: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<InvokeToolResponse, SomaError> {
        if let Some(exec_res) = self.execute_async_subagent_tool(session_id, &call).await {
            let exec = exec_res?;
            return self.record_tool_execution(session_id, turn_index, &call, exec, timestamp_ms);
        }
        if let Some(exec_res) = self.execute_async_v3_builtin_tool(session_id, &call).await {
            let exec = exec_res?;
            return self.record_tool_execution(session_id, turn_index, &call, exec, timestamp_ms);
        }
        if let Some(exec_res) = self.execute_session_builtin_tool(session_id, &call, timestamp_ms) {
            let exec = exec_res?;
            return self.record_tool_execution(session_id, turn_index, &call, exec, timestamp_ms);
        }
        // Dispatch MCP extension tools (stdio + HTTP/SSE) asynchronously with fault isolation.
        if self.mcp.lookup_tool(&call.tool_name).is_some() {
            let (exec, degraded) = match self
                .mcp
                .call_tool_async(&call.tool_name, &call.arguments, call.timeout_ms)
                .await
            {
                Ok(out) => {
                    let (output_preview, offloaded_handle) =
                        if out.output_text.len() > DEFAULT_INLINE_TOOL_BUDGET {
                            match self.ops.put(out.output_text.clone()) {
                                Ok(handle) => {
                                    let preview = self
                                        .ops
                                        .preview(&handle, DEFAULT_INLINE_TOOL_BUDGET)
                                        .unwrap_or_else(|_| {
                                            out.output_text
                                                .chars()
                                                .take(DEFAULT_INLINE_TOOL_BUDGET)
                                                .collect()
                                        });
                                    (preview, Some(handle))
                                }
                                Err(_) => (out.output_text, None),
                            }
                        } else {
                            (out.output_text, None)
                        };
                    (
                        ToolExecutionOutput {
                            ok: out.ok,
                            output_preview,
                            offloaded_handle,
                            unified_diff: None,
                            error: out.error,
                            duration_ms: out.duration_ms,
                            sandbox_probe: None,
                        },
                        None,
                    )
                }
                Err(McpCallError::NotFound(name)) => (
                    ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(format!("MCP tool not found: {name}")),
                        duration_ms: 0,
                        sandbox_probe: None,
                    },
                    None,
                ),
                Err(McpCallError::Degraded {
                    extension_id,
                    diagnostic,
                }) => (
                    ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(format!(
                            "extension '{extension_id}' degraded and isolated: {diagnostic}"
                        )),
                        duration_ms: 0,
                        sandbox_probe: None,
                    },
                    Some((extension_id, diagnostic)),
                ),
            };
            if let Some((ext_id, diag)) = degraded {
                self.handle_mcp_degraded(&ext_id, diag);
            }
            return self.record_tool_execution(session_id, turn_index, &call, exec, timestamp_ms);
        }
        // Capture a content-addressed checkpoint before edit_file / write_file mutates disk.
        if matches!(call.tool_name.as_str(), "edit_file" | "write_file")
            && let Some(rel_path) = call
                .arguments
                .get("path")
                .or_else(|| call.arguments.get("file_path"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            && let Ok(store) = WorkspaceCheckpointStore::new(&self.config.data_dir, session_id)
            && let Ok(cp) = store.capture_before_write(
                &self.ops.workspace_root(),
                turn_index,
                &format!("{} {}", call.tool_name, rel_path),
                &[rel_path.to_string()],
                timestamp_ms,
            )
        {
            self.emit(BridgeEvent::CheckpointCreated {
                session_id: session_id.to_string(),
                checkpoint_id: cp.checkpoint_id,
                turn_index: cp.turn_index,
            });
        }
        let ops = Arc::clone(&self.ops);
        let mcp = Arc::clone(&self.mcp);
        let call_clone = call.clone();
        let cancel_owned = cancel.cloned();
        let events_tx = self.events.clone();
        let sess_id = session_id.to_string();
        let (exec, degraded) = tokio::task::spawn_blocking(move || {
            execute_tool_call_blocking_with_hooks(
                ops.as_ref(),
                mcp.as_ref(),
                &call_clone,
                DEFAULT_INLINE_TOOL_BUDGET,
                cancel_owned.as_ref(),
                Some(&events_tx),
                Some(&sess_id),
            )
        })
        .await
        .map_err(|err| SomaError::Io(format!("tool execution join failed: {err}")))??;
        if let Some((ext_id, diag)) = degraded {
            self.handle_mcp_degraded(&ext_id, diag);
        }
        self.record_tool_execution(session_id, turn_index, &call, exec, timestamp_ms)
    }

    async fn execute_async_v3_builtin_tool(
        &self,
        session_id: &str,
        call: &ToolCallRequest,
    ) -> Option<Result<ToolExecutionOutput, SomaError>> {
        let started = Instant::now();
        let out = match call.tool_name.as_str() {
            "load_skill" => {
                let name = call
                    .arguments
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                let max_bytes = call
                    .arguments
                    .get("max_bytes")
                    .and_then(serde_json::Value::as_u64)
                    .map_or(32 * 1024, |n| (n as usize).clamp(256, 128 * 1024));
                let skills = self.list_skills();
                match crate::skills_discovery::read_skill_body(&skills, name, max_bytes) {
                    Ok(body) => Ok(ToolExecutionOutput {
                        ok: true,
                        output_preview: body,
                        offloaded_handle: None,
                        unified_diff: None,
                        error: None,
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                    Err(err) => Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                }
            }
            "web_fetch" => {
                let url = call
                    .arguments
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                let max_bytes = call
                    .arguments
                    .get("max_bytes")
                    .and_then(serde_json::Value::as_u64)
                    .map_or(64 * 1024, |n| n as usize);
                let timeout_ms = call
                    .arguments
                    .get("timeout_ms")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(crate::web_fetch::DEFAULT_WEB_FETCH_TIMEOUT_MS);
                match crate::web_fetch::fetch_url_text(url, max_bytes, timeout_ms).await {
                    Ok(res) => Ok(ToolExecutionOutput {
                        ok: true,
                        output_preview: serde_json::to_string_pretty(&res).unwrap_or(res.text),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: None,
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                    Err(err) => Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                }
            }
            "start_background_command" => {
                let command = call
                    .arguments
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let profile = *self.sandbox_profile.read();
                let fail_closed = *self.sandbox_fail_closed.read();
                let managed = self.managed_sandbox.read().clone();
                match self.bg_processes.start_with_policy(
                    session_id,
                    &self.ops.workspace_root(),
                    command,
                    profile,
                    crate::process_manager::ProcessExecutionLimits::default(),
                    fail_closed,
                    &managed,
                ) {
                    Ok(info) => {
                        let sbx = Some(info.sandbox_report.clone());
                        self.emit(BridgeEvent::BackgroundProcessUpdated {
                            session_id: session_id.to_string(),
                            proc_id: info.proc_id.clone(),
                            status: "running".to_string(),
                        });
                        Ok(ToolExecutionOutput {
                            ok: true,
                            output_preview: serde_json::to_string_pretty(&info).unwrap_or_default(),
                            offloaded_handle: None,
                            unified_diff: None,
                            error: None,
                            duration_ms: started.elapsed().as_millis() as u64,
                            sandbox_probe: sbx,
                        })
                    }
                    Err(err) => Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                }
            }
            "background_command_status" => {
                let proc_id = call
                    .arguments
                    .get("proc_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                let tail_lines = call
                    .arguments
                    .get("tail_lines")
                    .and_then(serde_json::Value::as_u64)
                    .map_or(80, |n| (n as usize).clamp(1, 500));
                match self.bg_processes.status(proc_id, tail_lines) {
                    Ok(st) => Ok(ToolExecutionOutput {
                        ok: true,
                        output_preview: serde_json::to_string_pretty(&st).unwrap_or_default(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: None,
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                    Err(err) => Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                }
            }
            "stop_background_command" => {
                let proc_id = call
                    .arguments
                    .get("proc_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                match self.bg_processes.stop(proc_id) {
                    Ok(info) => {
                        self.emit(BridgeEvent::BackgroundProcessUpdated {
                            session_id: session_id.to_string(),
                            proc_id: info.proc_id.clone(),
                            status: "stopped".to_string(),
                        });
                        Ok(ToolExecutionOutput {
                            ok: true,
                            output_preview: serde_json::to_string_pretty(&info).unwrap_or_default(),
                            offloaded_handle: None,
                            unified_diff: None,
                            error: None,
                            duration_ms: started.elapsed().as_millis() as u64,
                            sandbox_probe: None,
                        })
                    }
                    Err(err) => Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: started.elapsed().as_millis() as u64,
                        sandbox_probe: None,
                    }),
                }
            }
            _ => return None,
        };
        Some(out)
    }

    fn execute_session_builtin_tool(
        &self,
        session_id: &str,
        call: &ToolCallRequest,
        timestamp_ms: u64,
    ) -> Option<Result<ToolExecutionOutput, SomaError>> {
        match call.tool_name.as_str() {
            "context_recall" => Some(self.exec_context_recall(session_id, &call.arguments)),
            "compact_context" => {
                Some(self.exec_compact_context(session_id, &call.arguments, timestamp_ms))
            }
            "delegate_subagent" | "subagent_status" => Some(Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some(format!(
                    "tool '{}' requires async execution via invoke_tool_async",
                    call.tool_name
                )),
                duration_ms: 0,
                sandbox_probe: None,
            })),
            _ => None,
        }
    }

    pub(super) fn record_tool_execution(
        &self,
        session_id: &str,
        turn_index: u64,
        call: &ToolCallRequest,
        exec: ToolExecutionOutput,
        timestamp_ms: u64,
    ) -> Result<InvokeToolResponse, SomaError> {
        let (result, preview_or_err) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;

            let final_preview = if call.tool_name == "context_recall" {
                exec.output_preview
            } else {
                let policy = IngressPolicy::default();
                let raw_tokens = (exec.output_preview.chars().count() as u64).div_ceil(4);
                let outcome = offload_tool_output(
                    active.shadow.as_ref(),
                    &call.call_id,
                    &call.tool_name,
                    exec.ok,
                    exec.error.as_deref(),
                    &exec.output_preview,
                    &policy,
                    timestamp_ms,
                );
                if outcome.offloaded || outcome.fail_closed_reason.is_some() {
                    let tokens_before = outcome.estimated_tokens.max(raw_tokens);
                    let tokens_after = (outcome.content.chars().count() as u64).div_ceil(4);
                    let seq = active.spine_log.records().len() as u64 + 1;
                    let reason = outcome.fail_closed_reason.clone().unwrap_or_else(|| {
                        format!(
                            "ingress offload tool={} failure={}",
                            call.tool_name, outcome.is_failure
                        )
                    });
                    active.spine_log.append(SpineDecisionRecord {
                        seq,
                        session_id: session_id.to_string(),
                        timestamp_ms,
                        turn_index,
                        kind: SpineDecisionKind::IngressOffload,
                        estimated_tokens_before: tokens_before,
                        estimated_tokens_after: tokens_after,
                        estimated_saved_tokens: tokens_before.saturating_sub(tokens_after),
                        estimated_rewrite_tokens: 0,
                        shadow_ref: outcome.shadow_ref.clone(),
                        reason,
                    })?;
                }
                outcome.content
            };

            let result = ToolCallResult {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                ok: exec.ok,
                output: serde_json::json!({
                    "preview": final_preview,
                    "offloaded_handle": exec.offloaded_handle,
                    "sandbox_probe": exec.sandbox_probe,
                }),
                error: exec.error.clone(),
                duration_ms: Some(exec.duration_ms),
            };
            active.ledger.append_event(
                timestamp_ms,
                RolloutEvent::ToolResultRecorded {
                    turn_index,
                    result: result.clone(),
                },
            )?;
            let preview_or_err = if exec.ok {
                final_preview
            } else {
                exec.error.unwrap_or(final_preview)
            };
            (result, preview_or_err)
        };
        let preview_for_hook = preview_or_err.clone();
        self.emit(BridgeEvent::ToolCallFinished {
            session_id: session_id.to_string(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            ok: exec.ok,
            output_preview: preview_or_err,
            offloaded_handle: exec.offloaded_handle.clone(),
            unified_diff: exec.unified_diff.clone(),
            sandbox_probe: exec.sandbox_probe.clone(),
        });
        let _ = self.run_session_hooks(
            session_id,
            HookEventV1::PostToolUse,
            Some(&call.tool_name),
            serde_json::json!({
                "event": "post_tool_use",
                "session_id": session_id,
                "call_id": call.call_id,
                "tool_name": call.tool_name,
                "ok": exec.ok,
                "output_preview": preview_for_hook,
                "error": result.error,
            }),
        );
        Ok(InvokeToolResponse {
            status: "executed".to_string(),
            result: Some(result),
            offloaded_handle: exec.offloaded_handle,
            unified_diff: exec.unified_diff,
            approval: None,
            continuation: None,
        })
    }
}

#[derive(Debug)]
pub(super) struct BridgeOpsView<'a> {
    pub(super) workspace: &'a LocalWorkspaceOps,
    pub(super) mcp: &'a McpRuntime,
}

impl ToolDirectory for BridgeOpsView<'_> {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let mut out = self.workspace.list_directory()?;
        out.extend(self.mcp.list_directory());
        Ok(out)
    }

    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let mut out = self.workspace.search_tools(query)?;
        let q = query.trim().to_ascii_lowercase();
        for entry in self.mcp.list_directory() {
            if q.is_empty()
                || entry.name.to_ascii_lowercase().contains(&q)
                || entry.summary.to_ascii_lowercase().contains(&q)
                || entry
                    .tags
                    .iter()
                    .any(|tag| tag.to_ascii_lowercase().contains(&q))
            {
                out.push(entry);
            }
        }
        Ok(out)
    }
}

impl SchemaLoader for BridgeOpsView<'_> {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            if let Ok(mut loaded) = self.workspace.load_schemas(std::slice::from_ref(name)) {
                out.append(&mut loaded);
            } else if let Some(mcp_schema) = self.mcp.load_schema(name) {
                out.push(mcp_schema);
            } else {
                return Err(OpsError::UnknownTool(name.clone()));
            }
        }
        Ok(out)
    }
}

impl ExecutorPolicy for BridgeOpsView<'_> {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        self.workspace.evaluate(call)
    }
}

impl ResultStore for BridgeOpsView<'_> {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError> {
        self.workspace.put(payload)
    }

    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError> {
        self.workspace.read_range(handle, offset, limit)
    }

    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError> {
        self.workspace.preview(handle, max_bytes)
    }
}

impl CapabilityProbe for BridgeOpsView<'_> {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        self.workspace.probe_capabilities()
    }
}

pub(super) fn execute_tool_call_blocking_with_hooks(
    ops: &LocalWorkspaceOps,
    mcp: &McpRuntime,
    call: &ToolCallRequest,
    inline_byte_budget: usize,
    cancel: Option<&CancelToken>,
    events: Option<&broadcast::Sender<BridgeEvent>>,
    session_id: Option<&str>,
) -> Result<(ToolExecutionOutput, Option<(String, String)>), SomaError> {
    if ops.lookup_access_mode(&call.tool_name).is_ok() {
        let on_chunk_cb = events.zip(session_id).map(|(tx, sid)| {
            let tx = tx.clone();
            let sid = sid.to_string();
            let call_id = call.call_id.clone();
            let tool_name = call.tool_name.clone();
            move |stream: &str, chunk: &str| {
                let _ = tx.send(BridgeEvent::ToolOutputDelta {
                    session_id: sid.clone(),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    stream: stream.to_string(),
                    chunk: chunk.to_string(),
                });
            }
        });
        let on_chunk_ref: Option<&crate::CommandChunkFn> =
            on_chunk_cb.as_ref().map(|cb| cb as &crate::CommandChunkFn);
        let out =
            ops.execute_single_approved_with_hooks(call, inline_byte_budget, cancel, on_chunk_ref)?;
        return Ok((out, None));
    }
    match mcp.call_tool(&call.tool_name, &call.arguments, call.timeout_ms) {
        Ok(res) => {
            let budget = if inline_byte_budget == 0 {
                DEFAULT_INLINE_TOOL_BUDGET
            } else {
                inline_byte_budget
            };
            let (output_preview, offloaded_handle) = if res.output_text.len() > budget {
                let handle = ResultStore::put(ops, res.output_text)
                    .map_err(|err| SomaError::Io(err.to_string()))?;
                let preview = ResultStore::preview(ops, &handle, budget)
                    .map_err(|err| SomaError::Io(err.to_string()))?;
                (preview, Some(handle))
            } else {
                (res.output_text, None)
            };
            Ok((
                ToolExecutionOutput {
                    ok: res.ok,
                    output_preview,
                    offloaded_handle,
                    unified_diff: None,
                    error: res.error,
                    duration_ms: res.duration_ms,
                    sandbox_probe: None,
                },
                None,
            ))
        }
        Err(McpCallError::Degraded {
            extension_id,
            diagnostic,
        }) => Ok((
            ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some(diagnostic.clone()),
                duration_ms: 0,
                sandbox_probe: None,
            },
            Some((extension_id, diagnostic)),
        )),
        Err(McpCallError::NotFound(name)) => {
            Err(SomaError::InvalidRequest(format!("unknown tool: {name}")))
        }
    }
}

pub(super) fn format_tool_result_for_llm(result: &ToolCallResult) -> String {
    let status = if result.ok { "ok" } else { "error" };
    let mut text = format!(
        "tool={} call_id={} status={status}",
        result.tool_name, result.call_id
    );
    if let Some(err) = result.error.as_deref()
        && !err.is_empty()
    {
        text.push_str(&format!("\nerror={err}"));
    }
    if let Some(preview) = result
        .output
        .get("preview")
        .and_then(serde_json::Value::as_str)
        && !preview.is_empty()
    {
        text.push_str(&format!("\n{preview}"));
    } else if !result.output.is_null() {
        text.push_str(&format!("\n{}", result.output));
    }
    text
}

pub(super) fn is_session_builtin_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "context_recall"
            | "compact_context"
            | "delegate_subagent"
            | "subagent_status"
            | "load_skill"
            | "web_fetch"
            | "start_background_command"
            | "background_command_status"
            | "stop_background_command"
    )
}
