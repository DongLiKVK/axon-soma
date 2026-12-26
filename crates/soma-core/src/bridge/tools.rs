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
use axon_protocol::{ExecDecision, SegmentKind, ToolAccessMode, ToolCallRequest, ToolCallResult};
use axon_session::RolloutEvent;
use tokio::sync::broadcast;
use uuid::Uuid;

use super::approvals::PreparedToolCall;
use super::session_ops::validate_session_id;
use super::{ActiveSession, DEFAULT_INLINE_TOOL_BUDGET, SessionBridge};
use crate::{
    BridgeEvent, HookEventV1, InvokeToolRequest, InvokeToolResponse, LocalWorkspaceOps, LspManager,
    McpCallError, McpRuntime, PendingUserQuestion, PermissionMode, PlanSessionState, SomaError,
    TodoItem, TodoStatus, ToolExecutionOutput, ToolSourceDescriptor, ToolsOverview,
    WorkspaceCheckpointStore, WorkspaceConfigView, write_plan_markdown,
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
        self.lsp.set_workspace_root(canonical.clone());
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

    fn capture_file_checkpoint_before_mutation(
        &self,
        session_id: &str,
        turn_index: u64,
        call: &ToolCallRequest,
        timestamp_ms: u64,
    ) {
        if !matches!(
            call.tool_name.as_str(),
            "edit_file" | "write_file" | "remove_file"
        ) {
            return;
        }
        let Some(raw_path) = call
            .arguments
            .get("path")
            .or_else(|| call.arguments.get("file_path"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let ws_root = self.ops.workspace_root();
        let rel_path = crate::workspace_ops::normalize_workspace_rel_for_policy(&ws_root, raw_path);
        if let Ok(store) = WorkspaceCheckpointStore::new(&self.config.data_dir, session_id)
            && let Ok(cp) = store.capture_before_write(
                &ws_root,
                turn_index,
                &format!("{} {}", call.tool_name, rel_path),
                &[rel_path],
                timestamp_ms,
            )
        {
            self.emit(BridgeEvent::CheckpointCreated {
                session_id: session_id.to_string(),
                checkpoint_id: cp.checkpoint_id,
                turn_index: cp.turn_index,
            });
        }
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
            PreparedToolCall::Execute { call, wrapper } => {
                if let Some(exec_res) =
                    self.execute_session_builtin_tool(session_id, &call, timestamp_ms)
                {
                    let exec = exec_res?;
                    return self.record_tool_execution_with_wrapper(
                        session_id,
                        turn_index,
                        &call,
                        wrapper.as_deref(),
                        exec,
                        timestamp_ms,
                        None,
                    );
                }
                self.capture_file_checkpoint_before_mutation(
                    session_id,
                    turn_index,
                    &call,
                    timestamp_ms,
                );
                let budget = crate::inline_budget_for_tool(&call.tool_name);
                let (exec, degraded) = execute_tool_call_blocking_with_hooks(
                    self.ops.as_ref(),
                    self.mcp.as_ref(),
                    &call,
                    budget,
                    None,
                    Some(&self.events),
                    Some(session_id),
                    None,
                )?;
                if let Some((ext_id, diag)) = degraded {
                    self.handle_mcp_degraded(&ext_id, diag);
                }
                self.record_tool_execution_with_wrapper(
                    session_id,
                    turn_index,
                    &call,
                    wrapper.as_deref(),
                    exec,
                    timestamp_ms,
                    None,
                )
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
            PreparedToolCall::Execute { call, wrapper } => {
                self.execute_and_record_tool_async_with_wrapper(
                    session_id,
                    turn_index,
                    call,
                    wrapper.as_deref(),
                    timestamp_ms,
                    None,
                    None,
                    None,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_and_record_tool_async_with_wrapper(
        &self,
        session_id: &str,
        turn_index: u64,
        call: ToolCallRequest,
        wrapper_tool_name: Option<&str>,
        timestamp_ms: u64,
        cancel: Option<&CancelToken>,
        turn_deadline: Option<Instant>,
        budget_hint: Option<&str>,
    ) -> Result<InvokeToolResponse, SomaError> {
        if let Some(exec_fut) = self.execute_async_subagent_tool(session_id, &call) {
            let exec = exec_fut.await?;
            return self.record_tool_execution_with_wrapper(
                session_id,
                turn_index,
                &call,
                wrapper_tool_name,
                exec,
                timestamp_ms,
                budget_hint,
            );
        }
        if let Some(exec_res) = self.execute_async_v3_builtin_tool(session_id, &call).await {
            let exec = exec_res?;
            return self.record_tool_execution_with_wrapper(
                session_id,
                turn_index,
                &call,
                wrapper_tool_name,
                exec,
                timestamp_ms,
                budget_hint,
            );
        }
        if let Some(exec_res) = self.execute_session_builtin_tool(session_id, &call, timestamp_ms) {
            let exec = exec_res?;
            return self.record_tool_execution_with_wrapper(
                session_id,
                turn_index,
                &call,
                wrapper_tool_name,
                exec,
                timestamp_ms,
                budget_hint,
            );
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
            return self.record_tool_execution_with_wrapper(
                session_id,
                turn_index,
                &call,
                wrapper_tool_name,
                exec,
                timestamp_ms,
                budget_hint,
            );
        }
        // Capture a content-addressed checkpoint before edit_file / write_file / remove_file mutates disk.
        self.capture_file_checkpoint_before_mutation(session_id, turn_index, &call, timestamp_ms);
        let ops = Arc::clone(&self.ops);
        let mcp = Arc::clone(&self.mcp);
        let call_clone = call.clone();
        let cancel_owned = cancel.cloned();
        let events_tx = self.events.clone();
        let sess_id = session_id.to_string();
        let budget = crate::inline_budget_for_tool(&call.tool_name);
        let (mut exec, degraded) = tokio::task::spawn_blocking(move || {
            execute_tool_call_blocking_with_hooks(
                ops.as_ref(),
                mcp.as_ref(),
                &call_clone,
                budget,
                cancel_owned.as_ref(),
                Some(&events_tx),
                Some(&sess_id),
                turn_deadline,
            )
        })
        .await
        .map_err(|err| SomaError::Io(format!("tool execution join failed: {err}")))??;
        if let Some((ext_id, diag)) = degraded {
            self.handle_mcp_degraded(&ext_id, diag);
        }
        if exec.ok
            && matches!(
                call.tool_name.as_str(),
                "edit_file" | "multi_replace" | "write_file"
            )
        {
            let edited_paths =
                extract_edited_rel_paths(&self.ops.workspace_root(), &call.arguments);
            if !edited_paths.is_empty() {
                let lsp = Arc::clone(&self.lsp);
                if let Ok(Some(diag_summary)) = tokio::task::spawn_blocking(move || {
                    lsp.notify_files_changed_and_collect(&edited_paths)
                })
                .await
                {
                    if !exec.output_preview.is_empty() {
                        exec.output_preview.push_str("\n\n");
                    }
                    exec.output_preview.push_str("<lsp_diagnostics>\n");
                    exec.output_preview.push_str(&diag_summary);
                    exec.output_preview.push_str("\n</lsp_diagnostics>");
                }
            }
        }
        self.record_tool_execution_with_wrapper(
            session_id,
            turn_index,
            &call,
            wrapper_tool_name,
            exec,
            timestamp_ms,
            budget_hint,
        )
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
            "lsp_diagnostics" | "lsp_definition" | "lsp_references" => {
                let lsp = Arc::clone(&self.lsp);
                let tool_name = call.tool_name.clone();
                let args = call.arguments.clone();
                match tokio::task::spawn_blocking(move || {
                    exec_lsp_tool_blocking(&lsp, &tool_name, &args)
                })
                .await
                {
                    Ok(res) => res,
                    Err(err) => Err(SomaError::Io(format!("LSP tool join failed: {err}"))),
                }
            }
            "race_worktree_candidates" => match parse_race_worktree_request(&call.arguments) {
                Ok(req) => match self.race_worktree_candidates(session_id, req).await {
                    Ok(report) => Ok(ToolExecutionOutput {
                        ok: true,
                        output_preview: serde_json::to_string_pretty(&report).unwrap_or_default(),
                        offloaded_handle: None,
                        unified_diff: report.winner_unified_diff.clone(),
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
                },
                Err(err) => Ok(ToolExecutionOutput {
                    ok: false,
                    output_preview: String::new(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: Some(err.to_string()),
                    duration_ms: started.elapsed().as_millis() as u64,
                    sandbox_probe: None,
                }),
            },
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
            "load_tools" => Some(self.exec_load_tools(session_id, &call.arguments)),
            "todo_write" => Some(self.exec_todo_write(session_id, &call.arguments)),
            "ask_user" => Some(self.exec_ask_user(session_id, call, timestamp_ms)),
            "enter_plan_mode" => Some(self.exec_enter_plan_mode(session_id, &call.arguments)),
            "submit_plan" => Some(self.exec_submit_plan(session_id, &call.arguments)),
            "plan_validate_dag" => Some(self.exec_plan_validate_dag(&call.arguments)),
            "race_worktree_candidates" => {
                Some(self.exec_race_worktree_candidates_sync(session_id, &call.arguments))
            }
            "lsp_diagnostics" | "lsp_definition" | "lsp_references" => Some(
                exec_lsp_tool_blocking(self.lsp.as_ref(), &call.tool_name, &call.arguments),
            ),
            "delegate_subagent" | "subagent_status" | "wait_subagent" | "review_subagent_diff" => {
                Some(Ok(ToolExecutionOutput {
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
                }))
            }
            _ => None,
        }
    }

    fn exec_load_tools(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let ops_view = BridgeOpsView {
            workspace: self.ops.as_ref(),
            mcp: self.mcp.as_ref(),
        };
        let requested_names: Vec<String> = args
            .get("names")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let query = args
            .get("query")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let list_all = args
            .get("list_all")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            || (requested_names.is_empty() && query.is_none());

        let mut candidates = std::collections::BTreeSet::new();
        for name in &requested_names {
            candidates.insert(name.clone());
        }
        let mut matched_entries = Vec::new();
        if let Some(q) = query {
            let found = ops_view
                .search_tools(q)
                .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
            for entry in found {
                candidates.insert(entry.name.clone());
                matched_entries.push(entry);
            }
        }

        let effective_mode = self.effective_tool_loading_mode_for_session(session_id)?;
        let core_tools = SessionBridge::core_tools_for_effective_mode(effective_mode);

        let mut newly_activated = Vec::new();
        let mut already_active = Vec::new();
        let mut unknown_names = Vec::new();
        let mut valid_to_activate = std::collections::BTreeSet::new();
        let mut loaded_schemas_json: Vec<serde_json::Value> = Vec::new();
        for name in candidates {
            match ops_view.load_schemas(std::slice::from_ref(&name)) {
                Ok(mut loaded) => {
                    if core_tools.is_some_and(|list| list.contains(&name.as_str())) {
                        already_active.push(name);
                    } else {
                        if let Some(item) = loaded.pop() {
                            loaded_schemas_json.push(serde_json::json!({
                                "name": item.schema.name,
                                "access_mode": item.schema.access_mode,
                                "description": item.schema.description,
                                "parameters": item.schema.input_schema,
                            }));
                        }
                        valid_to_activate.insert(name);
                    }
                }
                Err(_) => {
                    unknown_names.push(name);
                }
            }
        }

        let active_extended_tools: Vec<String> = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            for name in valid_to_activate {
                if active.activated_tools.insert(name.clone()) {
                    newly_activated.push(name);
                } else {
                    already_active.push(name);
                }
            }
            active.activated_tools.iter().cloned().collect()
        };

        let fallback_catalog = query.is_some()
            && matched_entries.is_empty()
            && newly_activated.is_empty()
            && already_active.is_empty();
        let catalog_entries: Vec<ToolDirectoryEntry> = if list_all || fallback_catalog {
            let all = ops_view
                .list_directory()
                .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
            all.into_iter()
                .filter(|entry| !core_tools.is_some_and(|list| list.contains(&entry.name.as_str())))
                .filter(|entry| {
                    fallback_catalog || !active_extended_tools.iter().any(|a| a == &entry.name)
                })
                .collect()
        } else {
            let mut by_name = std::collections::BTreeMap::new();
            for entry in matched_entries {
                by_name.insert(entry.name.clone(), entry);
            }
            by_name.into_values().collect()
        };
        let catalog: Vec<serde_json::Value> = catalog_entries
            .into_iter()
            .map(|entry| {
                let short_summary: String = entry.summary.chars().take(120).collect();
                serde_json::json!({
                    "name": entry.name,
                    "access_mode": entry.access_mode,
                    "summary": short_summary,
                })
            })
            .collect();

        let preview = serde_json::to_string_pretty(&serde_json::json!({
            "newly_activated": newly_activated,
            "already_active": already_active,
            "active_extended_tools": active_extended_tools,
            "unknown_names": unknown_names,
            "schemas": loaded_schemas_json,
            "catalog": catalog,
            "fallback_catalog": fallback_catalog,
            "usage_hint": "Call extended tools via invoke_tool(name=\"<tool_name>\", arguments={...}) to preserve KV cache.",
        }))
        .unwrap_or_default();

        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: preview,
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }

    fn exec_todo_write(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let Some(raw_items) = args.get("todos").and_then(serde_json::Value::as_array) else {
            return Err(SomaError::InvalidRequest(
                "todo_write requires a 'todos' array".to_string(),
            ));
        };
        let mut todos = Vec::with_capacity(raw_items.len());
        for (idx, item) in raw_items.iter().enumerate() {
            let id = item
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    SomaError::InvalidRequest(format!("todos[{idx}] requires non-empty 'id'"))
                })?
                .to_string();
            let content = item
                .get("content")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    SomaError::InvalidRequest(format!("todos[{idx}] requires non-empty 'content'"))
                })?
                .to_string();
            let status_str = item
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("pending");
            let status = match status_str.trim().to_ascii_lowercase().as_str() {
                "pending" => TodoStatus::Pending,
                "in_progress" => TodoStatus::InProgress,
                "completed" => TodoStatus::Completed,
                other => {
                    return Err(SomaError::InvalidRequest(format!(
                        "todos[{idx}] invalid status '{other}'; expected pending, in_progress, or completed"
                    )));
                }
            };
            todos.push(TodoItem {
                id,
                content,
                status,
            });
        }
        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.todos = todos.clone();
        }
        self.emit(BridgeEvent::TodoUpdated {
            session_id: session_id.to_string(),
            todos: todos.clone(),
        });
        let preview = serde_json::to_string_pretty(&serde_json::json!({
            "count": todos.len(),
            "todos": todos,
        }))
        .unwrap_or_default();
        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: preview,
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }

    fn exec_ask_user(
        &self,
        session_id: &str,
        call: &ToolCallRequest,
        timestamp_ms: u64,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let question_text = call
            .arguments
            .get("question")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SomaError::InvalidRequest("ask_user requires non-empty 'question'".to_string())
            })?
            .to_string();
        let options = call
            .arguments
            .get("options")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let context = call
            .arguments
            .get("context")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let allow_freeform = call
            .arguments
            .get("allow_freeform")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);

        let question = PendingUserQuestion {
            question_id: format!("q_{}", &Uuid::new_v4().simple().to_string()[..12]),
            session_id: session_id.to_string(),
            call_id: call.call_id.clone(),
            question: question_text,
            options,
            context,
            allow_freeform,
            created_at_ms: timestamp_ms,
        };
        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.pending_question = Some(question.clone());
        }
        self.emit(BridgeEvent::AskUserRequested {
            session_id: session_id.to_string(),
            question: question.clone(),
        });
        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: serde_json::to_string_pretty(&serde_json::json!({
                "status": "awaiting_user_answer",
                "question_id": question.question_id,
                "question": question.question,
                "options": question.options,
            }))
            .unwrap_or_default(),
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }

    fn exec_enter_plan_mode(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let requested_target = args
            .get("target_permission_mode")
            .and_then(serde_json::Value::as_str)
            .and_then(PermissionMode::parse_str);
        let reason = args
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (mode_changed, target_mode) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let saved_target = requested_target.or_else(|| {
                (active.permission_mode != PermissionMode::PlanOnly)
                    .then_some(active.permission_mode)
            });
            let changed = active.permission_mode != PermissionMode::PlanOnly;
            active.permission_mode = PermissionMode::PlanOnly;
            active.plan_state = PlanSessionState::Drafting {
                target_permission_mode: saved_target,
                revision_feedback: None,
                revision_count: 0,
            };
            (changed, saved_target)
        };
        if mode_changed {
            self.emit(BridgeEvent::PermissionModeSwitched {
                session_id: session_id.to_string(),
                permission_mode: PermissionMode::PlanOnly,
            });
        }
        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: serde_json::to_string_pretty(&serde_json::json!({
                "status": "drafting_plan",
                "permission_mode": "plan_only",
                "target_permission_mode": target_mode,
                "reason": reason,
            }))
            .unwrap_or_default(),
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }

    fn exec_submit_plan(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let summary = args
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SomaError::InvalidRequest("submit_plan requires non-empty 'summary'".to_string())
            })?
            .to_string();
        let markdown = args
            .get("markdown")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SomaError::InvalidRequest("submit_plan requires non-empty 'markdown'".to_string())
            })?
            .to_string();
        let title = args
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Implementation Plan")
            .trim()
            .to_string();

        let (turn_index, target_permission_mode) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let turn = active.turn_count().max(1);
            let target = match &active.plan_state {
                PlanSessionState::Drafting {
                    target_permission_mode,
                    ..
                }
                | PlanSessionState::AwaitingApproval {
                    target_permission_mode,
                    ..
                } => *target_permission_mode,
                _ => (active.permission_mode != PermissionMode::PlanOnly)
                    .then_some(active.permission_mode),
            };
            (turn, target)
        };

        let (rel_path, _abs_path) = write_plan_markdown(
            &self.ops.workspace_root(),
            session_id,
            turn_index,
            &title,
            &summary,
            &markdown,
        )?;
        let plan_id = format!("plan_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let steps: Vec<String> = markdown
            .lines()
            .map(str::trim)
            .filter(|line| {
                line.starts_with("- ")
                    || line.starts_with("* ")
                    || line.chars().next().is_some_and(|c| c.is_ascii_digit())
                        && line.contains(". ")
            })
            .take(12)
            .map(str::to_string)
            .collect();
        let review_item = crate::PlanReviewItem {
            plan_id: plan_id.clone(),
            session_id: session_id.to_string(),
            title: title.clone(),
            summary: summary.clone(),
            steps,
            status: crate::PlanReviewStatus::Pending,
            created_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            feedback: None,
        };
        let mode_changed = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let changed = active.permission_mode != PermissionMode::PlanOnly;
            active.permission_mode = PermissionMode::PlanOnly;
            active.plan_state = PlanSessionState::AwaitingApproval {
                plan_id: plan_id.clone(),
                path: rel_path.clone(),
                summary: summary.clone(),
                target_permission_mode,
            };
            active.pending_plan_review = Some(review_item.clone());
            changed
        };
        if mode_changed {
            self.emit(BridgeEvent::PermissionModeSwitched {
                session_id: session_id.to_string(),
                permission_mode: PermissionMode::PlanOnly,
            });
        }
        self.emit(BridgeEvent::PlanReviewProposed {
            session_id: session_id.to_string(),
            plan: review_item,
        });
        self.emit(BridgeEvent::PlanReadyForReview {
            session_id: session_id.to_string(),
            plan_id: plan_id.clone(),
            path: rel_path.clone(),
            summary: summary.clone(),
        });
        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: serde_json::to_string_pretty(&serde_json::json!({
                "status": "awaiting_approval",
                "plan_id": plan_id,
                "path": rel_path,
                "summary": summary,
            }))
            .unwrap_or_default(),
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }

    fn exec_plan_validate_dag(
        &self,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let started = Instant::now();
        let raw_slices = match args.get("slices") {
            Some(val) => val.clone(),
            None => {
                return Ok(ToolExecutionOutput {
                    ok: false,
                    output_preview: String::new(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: Some("plan_validate_dag requires 'slices' array".to_string()),
                    duration_ms: started.elapsed().as_millis() as u64,
                    sandbox_probe: None,
                });
            }
        };
        let slices: Vec<crate::PlanParallelSlice> = match serde_json::from_value(raw_slices) {
            Ok(parsed) => parsed,
            Err(err) => {
                return Ok(ToolExecutionOutput {
                    ok: false,
                    output_preview: String::new(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: Some(format!("invalid 'slices' payload: {err}")),
                    duration_ms: started.elapsed().as_millis() as u64,
                    sandbox_probe: None,
                });
            }
        };
        let output = match crate::validate_plan_dag(&slices) {
            Ok(dag) => {
                let body = crate::ValidatePlanDagResponse {
                    ok: true,
                    valid: true,
                    dag: Some(dag),
                    error: None,
                    message: None,
                };
                ToolExecutionOutput {
                    ok: true,
                    output_preview: serde_json::to_string_pretty(&body).unwrap_or_default(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    sandbox_probe: None,
                }
            }
            Err(err) => {
                let msg = err.to_string();
                let body = crate::ValidatePlanDagResponse {
                    ok: false,
                    valid: false,
                    dag: None,
                    error: Some(err),
                    message: Some(msg.clone()),
                };
                ToolExecutionOutput {
                    ok: false,
                    output_preview: serde_json::to_string_pretty(&body).unwrap_or_default(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: Some(msg),
                    duration_ms: started.elapsed().as_millis() as u64,
                    sandbox_probe: None,
                }
            }
        };
        Ok(output)
    }

    fn exec_race_worktree_candidates_sync(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let started = Instant::now();
        let req = match parse_race_worktree_request(args) {
            Ok(parsed) => parsed,
            Err(err) => {
                return Ok(ToolExecutionOutput {
                    ok: false,
                    output_preview: String::new(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: Some(err.to_string()),
                    duration_ms: started.elapsed().as_millis() as u64,
                    sandbox_probe: None,
                });
            }
        };
        match self.race_worktree_candidates_blocking(session_id, req) {
            Ok(report) => Ok(ToolExecutionOutput {
                ok: true,
                output_preview: serde_json::to_string_pretty(&report).unwrap_or_default(),
                offloaded_handle: None,
                unified_diff: report.winner_unified_diff.clone(),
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_tool_execution_with_wrapper(
        &self,
        session_id: &str,
        turn_index: u64,
        call: &ToolCallRequest,
        wrapper_tool_name: Option<&str>,
        exec: ToolExecutionOutput,
        timestamp_ms: u64,
        budget_hint: Option<&str>,
    ) -> Result<InvokeToolResponse, SomaError> {
        let mut coprocessor_trigger: Option<(String, String)> = None;
        let recorded_tool_name = wrapper_tool_name.unwrap_or(&call.tool_name).to_string();
        let (result, preview_or_err) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;

            let mut final_preview = if call.tool_name == "context_recall" {
                exec.output_preview
            } else {
                let policy = IngressPolicy::default();
                let raw_tokens = (exec.output_preview.chars().count() as u64).div_ceil(4);
                let raw_for_cp = if let Some(ref handle) = exec.offloaded_handle {
                    self.ops
                        .preview(handle, 8_192)
                        .unwrap_or_else(|_| exec.output_preview.clone())
                } else {
                    exec.output_preview.clone()
                };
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
                if self.local_coprocessor_enabled() && self.engine.is_some() {
                    let archive_ref = outcome.shadow_ref.clone().or_else(|| {
                        exec.offloaded_handle
                            .as_ref()
                            .map(|h| format!("handle:{}", h.id))
                    });
                    if let Some(aref) = archive_ref {
                        coprocessor_trigger = Some((aref, raw_for_cp));
                    }
                }
                outcome.content
            };

            if exec.ok {
                active
                    .consecutive_tool_failures_by_name
                    .remove(&call.tool_name);
            } else {
                let streak = active
                    .consecutive_tool_failures_by_name
                    .entry(call.tool_name.clone())
                    .or_insert(0);
                *streak += 1;
                if let Some(hint) = super::repeat_failure_recovery_hint(&call.tool_name, *streak)
                    && !final_preview.contains(hint)
                    && !recent_visible_tool_results_contain(active, hint, 2)
                {
                    if !final_preview.is_empty() && !final_preview.ends_with('\n') {
                        final_preview.push('\n');
                    }
                    final_preview.push_str(hint);
                }
            }
            if let Some(hint) = budget_hint
                && !final_preview.contains(hint)
                && !recent_visible_tool_results_contain(active, hint, 1)
            {
                if !final_preview.is_empty() && !final_preview.ends_with('\n') {
                    final_preview.push('\n');
                }
                final_preview.push_str(hint);
            }

            let mut output_json = if call.tool_name == "todo_write"
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&final_preview)
            {
                serde_json::json!({
                    "preview": final_preview,
                    "todos": parsed.get("todos").cloned().unwrap_or(serde_json::Value::Null),
                    "offloaded_handle": exec.offloaded_handle,
                    "sandbox_probe": exec.sandbox_probe,
                })
            } else {
                serde_json::json!({
                    "preview": final_preview,
                    "offloaded_handle": exec.offloaded_handle,
                    "sandbox_probe": exec.sandbox_probe,
                })
            };
            if wrapper_tool_name.is_some()
                && let Some(obj) = output_json.as_object_mut()
            {
                obj.insert(
                    "invoked_tool".to_string(),
                    serde_json::Value::String(call.tool_name.clone()),
                );
            }
            let result = ToolCallResult {
                call_id: call.call_id.clone(),
                tool_name: recorded_tool_name.clone(),
                ok: exec.ok,
                output: output_json,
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
        if let Some((archive_ref, raw_text)) = coprocessor_trigger
            && let Some(engine) = self.engine.clone()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let events = self.events.clone();
            let hints_store = Arc::clone(&self.coprocessor_hints);
            let timeout_ms = *self.local_coprocessor_timeout_ms.read();
            let sid = session_id.to_string();
            let cid = call.call_id.clone();
            let tname = call.tool_name.clone();
            tokio::spawn(async move {
                let _ = super::swarm_engine::run_coprocessor_presummary(
                    engine,
                    events,
                    hints_store,
                    timeout_ms,
                    super::swarm_engine::CoprocessorPresummaryTask {
                        session_id: sid,
                        call_id: cid,
                        tool_name: tname,
                        archive_ref,
                        raw_text,
                    },
                )
                .await;
            });
        }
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
        let tokens = crate::workspace_ops::tokenize_tool_query(query);
        let mut combined = self.workspace.list_directory()?;
        combined.extend(self.mcp.list_directory());
        if tokens.is_empty() {
            return Ok(combined);
        }
        let mut scored: Vec<(u32, ToolDirectoryEntry)> = combined
            .into_iter()
            .filter_map(|entry| {
                let score = crate::workspace_ops::score_tool_directory_entry(&entry, &tokens);
                (score > 0).then_some((score, entry))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        Ok(scored.into_iter().map(|(_, entry)| entry).collect())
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

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_tool_call_blocking_with_hooks(
    ops: &LocalWorkspaceOps,
    mcp: &McpRuntime,
    call: &ToolCallRequest,
    inline_byte_budget: usize,
    cancel: Option<&CancelToken>,
    events: Option<&broadcast::Sender<BridgeEvent>>,
    session_id: Option<&str>,
    turn_deadline: Option<Instant>,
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
        let out = ops.execute_single_approved_with_options(
            call,
            inline_byte_budget,
            cancel,
            on_chunk_ref,
            turn_deadline,
        )?;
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
            | "load_tools"
            | "invoke_tool"
            | "todo_write"
            | "ask_user"
            | "lsp_diagnostics"
            | "lsp_definition"
            | "lsp_references"
            | "enter_plan_mode"
            | "submit_plan"
            | "plan_validate_dag"
            | "race_worktree_candidates"
            | "delegate_subagent"
            | "subagent_status"
            | "wait_subagent"
            | "review_subagent_diff"
            | "load_skill"
            | "web_fetch"
            | "start_background_command"
            | "background_command_status"
            | "stop_background_command"
    )
}

fn parse_race_worktree_request(
    args: &serde_json::Value,
) -> Result<crate::RaceWorktreeRequest, SomaError> {
    serde_json::from_value(args.clone()).map_err(|err| {
        SomaError::InvalidRequest(format!("invalid race_worktree_candidates arguments: {err}"))
    })
}

fn extract_edited_rel_paths(
    workspace_root: &std::path::Path,
    args: &serde_json::Value,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(p) = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let norm = crate::workspace_ops::normalize_workspace_rel_for_policy(workspace_root, p);
        out.push(norm);
    }
    if let Some(files) = args.get("files").and_then(serde_json::Value::as_array) {
        for item in files {
            if let Some(p) = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let norm =
                    crate::workspace_ops::normalize_workspace_rel_for_policy(workspace_root, p);
                if !out.iter().any(|existing| existing == &norm) {
                    out.push(norm);
                }
            }
        }
    }
    out
}

fn exec_lsp_tool_blocking(
    lsp: &LspManager,
    tool_name: &str,
    args: &serde_json::Value,
) -> Result<ToolExecutionOutput, SomaError> {
    let started = Instant::now();
    let preview = match tool_name {
        "lsp_diagnostics" => {
            let path = args.get("path").and_then(serde_json::Value::as_str);
            let max_items = args
                .get("max_items")
                .and_then(serde_json::Value::as_u64)
                .map_or(50, |n| n as usize);
            let report = lsp.diagnostics(path, max_items)?;
            let text = LspManager::format_diagnostics_report(&report);
            serde_json::to_string_pretty(&serde_json::json!({
                "available": report.available,
                "language": report.language,
                "diagnostics": report.diagnostics,
                "truncated": report.truncated,
                "diagnostic": report.diagnostic,
                "summary": text,
            }))
            .unwrap_or(text)
        }
        "lsp_definition" => {
            let path = args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let line = args
                .get("line")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1) as u32;
            let character = args
                .get("character")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1) as u32;
            let report = lsp.definition(path, line, character)?;
            serde_json::to_string_pretty(&report).unwrap_or_default()
        }
        "lsp_references" => {
            let path = args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let line = args
                .get("line")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1) as u32;
            let character = args
                .get("character")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1) as u32;
            let include_decl = args
                .get("include_declaration")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let report = lsp.references(path, line, character, include_decl)?;
            serde_json::to_string_pretty(&report).unwrap_or_default()
        }
        other => {
            return Err(SomaError::InvalidRequest(format!(
                "unknown LSP tool: {other}"
            )));
        }
    };
    Ok(ToolExecutionOutput {
        ok: true,
        output_preview: preview,
        offloaded_handle: None,
        unified_diff: None,
        error: None,
        duration_ms: started.elapsed().as_millis() as u64,
        sandbox_probe: None,
    })
}

/// Returns `true` if any visible `ToolOutput` fragment within the last `max_preceding_rounds`
/// assistant rounds contains `needle` (respects compaction and never mutates history).
fn recent_visible_tool_results_contain(
    active: &ActiveSession,
    needle: &str,
    max_preceding_rounds: usize,
) -> bool {
    let mut assistant_turns_seen = 0usize;
    for frag in active.history_fragments().iter().rev() {
        match frag.kind {
            SegmentKind::AssistantMessage => {
                assistant_turns_seen += 1;
                if assistant_turns_seen > max_preceding_rounds {
                    break;
                }
            }
            SegmentKind::ToolOutput if frag.content.contains(needle) => {
                return true;
            }
            _ => {}
        }
    }
    false
}
