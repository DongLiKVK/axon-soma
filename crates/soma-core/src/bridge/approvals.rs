use std::fs;

use axon_gateway::CancelToken;
use axon_observability::{TraceEventKind, TraceLevel, TraceSink};
use axon_protocol::{ExecDecision, ToolCallRequest, ToolCallResult};
use axon_session::RolloutEvent;
use uuid::Uuid;

use super::SessionBridge;
use super::session_ops::validate_session_id;
use crate::{
    ApplyWorktreeRequest, BridgeEvent, ExtensionRecordView, ExtensionsOverview, GitCommitRequest,
    HookBatchReport, HookDecision, HookEventV1, InstallExtensionRequest, InvokeToolResponse,
    MAX_ALLOWED_AUTO_TOOL_ROUNDS, PendingToolApproval, PermissionMode, PrDraftRequest,
    PrDraftResponse, ResolveApprovalRequest, SomaError, ToggleExtensionRequest,
    WorkspaceActionResponse, WorkspaceGitStatus, WorkspacePermissionRules, run_hooks,
};

pub(super) enum PreparedToolCall {
    Pending(Box<InvokeToolResponse>),
    Execute(ToolCallRequest),
}

impl SessionBridge {
    /// Lists pending user approval items for a session.
    pub fn list_approvals(&self, session_id: &str) -> Result<Vec<PendingToolApproval>, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.pending_approvals.values().cloned().collect())
    }

    /// Approves or rejects a pending mutating tool call by `approval_id`.
    ///
    /// When the tool call originated from a live LLM turn (or `continue_turn` is `true`) and no
    /// sibling approvals remain pending, automatically feeds the recorded tool result back to the
    /// configured gateway and attaches the resulting [`TurnOutcome`] in `continuation`.
    pub async fn resolve_approval(
        &self,
        session_id: &str,
        approval_id: &str,
        req: ResolveApprovalRequest,
    ) -> Result<InvokeToolResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let (approval, turn_index, has_remaining_approvals) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let found = active
                .pending_approvals
                .remove(approval_id)
                .ok_or_else(|| {
                    SomaError::SessionNotFound(format!("approval not found: {approval_id}"))
                })?;
            let turn_idx = active.turn_count();
            let remaining = !active.pending_approvals.is_empty();
            (found, turn_idx, remaining)
        };

        self.emit(BridgeEvent::ApprovalResolved {
            session_id: session_id.to_string(),
            approval_id: approval_id.to_string(),
            approved: req.approve,
            reason: req.reason.clone(),
        });

        let cancel = CancelToken::new();
        let _cancel_guard = self.register_active_cancel(session_id, cancel.clone());

        let mut response = if !req.approve {
            let reject_msg = req.reason.unwrap_or_else(|| "rejected by user".to_string());
            let result = ToolCallResult {
                call_id: approval.call.call_id.clone(),
                tool_name: approval.call.tool_name.clone(),
                ok: false,
                output: serde_json::json!({ "rejected": true }),
                error: Some(reject_msg.clone()),
                duration_ms: Some(0),
            };
            {
                let mut sessions = self.sessions.write();
                let active = sessions
                    .get_mut(session_id)
                    .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
                active.ledger.append_event(
                    req.timestamp_ms,
                    RolloutEvent::ToolResultRecorded {
                        turn_index,
                        result: result.clone(),
                    },
                )?;
            }
            self.emit(BridgeEvent::ToolCallFinished {
                session_id: session_id.to_string(),
                call_id: approval.call.call_id,
                tool_name: approval.call.tool_name,
                ok: false,
                output_preview: reject_msg,
                offloaded_handle: None,
                unified_diff: None,
                sandbox_probe: None,
            });
            InvokeToolResponse {
                status: "rejected".to_string(),
                result: Some(result),
                offloaded_handle: None,
                unified_diff: None,
                approval: None,
                continuation: None,
            }
        } else {
            self.execute_and_record_tool_async(
                session_id,
                turn_index,
                approval.call.clone(),
                req.timestamp_ms,
                Some(&cancel),
            )
            .await?
        };

        let want_continue = req.continue_turn.unwrap_or(approval.origin_from_llm);
        if want_continue && !has_remaining_approvals && self.gateway.read().is_some() {
            if cancel.is_cancelled() {
                self.emit(BridgeEvent::TurnCancelled {
                    session_id: session_id.to_string(),
                    turn_index,
                    reason: "turn cancelled by user".to_string(),
                });
                return Ok(response);
            }
            let max_rounds = self
                .max_auto_tool_rounds()
                .clamp(1, MAX_ALLOWED_AUTO_TOOL_ROUNDS);
            let (cont_outcome, next_calls) = self
                .execute_llm_round(
                    session_id,
                    None,
                    Vec::new(),
                    0,
                    Vec::new(),
                    None,
                    false,
                    true,
                    req.timestamp_ms,
                    Some(&cancel),
                )
                .await?;
            let final_outcome = if next_calls.is_empty() {
                cont_outcome
            } else {
                self.run_auto_tool_loop(
                    session_id,
                    cont_outcome,
                    next_calls,
                    &[],
                    true,
                    req.timestamp_ms,
                    max_rounds,
                    &cancel,
                )
                .await?
            };
            response.continuation = Some(final_outcome);
        }

        Ok(response)
    }

    pub(super) fn prepare_tool_call(
        &self,
        session_id: &str,
        turn_index: u64,
        mut call: ToolCallRequest,
        origin_from_llm: bool,
        timestamp_ms: u64,
    ) -> Result<PreparedToolCall, SomaError> {
        call.access_mode = self.lookup_tool_access_mode(&call.tool_name)?;
        let permission_mode = self
            .sessions
            .read()
            .get(session_id)
            .map_or(PermissionMode::SafeAuto, |active| active.permission_mode);
        let mut decision = self.ops.evaluate_with_mode(&call, permission_mode);
        if matches!(
            decision,
            ExecDecision::Allow { .. } | ExecDecision::PromptUser { .. }
        ) {
            let report = self.run_session_hooks(
                session_id,
                HookEventV1::PreToolUse,
                Some(&call.tool_name),
                serde_json::json!({
                    "event": "pre_tool_use",
                    "session_id": session_id,
                    "call_id": call.call_id,
                    "tool_name": call.tool_name,
                    "access_mode": call.access_mode,
                    "arguments": call.arguments,
                }),
            );
            if let HookDecision::Deny { reason } = report.decision {
                decision = ExecDecision::Deny { reason };
            }
        }
        let args_preview = serde_json::to_string(&call.arguments).unwrap_or_default();
        let args_preview_short = args_preview.chars().take(180).collect::<String>();

        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.trace.emit(
                TraceLevel::Info,
                timestamp_ms,
                TraceEventKind::PolicyEvaluated {
                    tool_name: call.tool_name.clone(),
                    decision: decision.clone(),
                },
            )?;
            active.ledger.append_event(
                timestamp_ms,
                RolloutEvent::ToolCallRecorded {
                    turn_index,
                    request: call.clone(),
                },
            )?;
        }

        self.emit(BridgeEvent::ToolCallProposed {
            session_id: session_id.to_string(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            access_mode: call.access_mode,
            arguments_preview: args_preview_short,
        });

        match decision {
            ExecDecision::Deny { reason } => Err(SomaError::InvalidRequest(reason)),
            ExecDecision::PromptUser { reason, summary } => {
                let mut unified_diff = self.ops.preview_call(&call)?;
                if unified_diff.is_none()
                    && let Some(mcp_tool) = self.mcp.lookup_tool(&call.tool_name)
                {
                    let args_pretty = serde_json::to_string_pretty(&call.arguments)
                        .unwrap_or_else(|_| call.arguments.to_string());
                    unified_diff = Some(format!(
                        "--- mcp: {}/{}\n+++ tool: {}\n{}",
                        mcp_tool.extension_id,
                        mcp_tool.server_name,
                        mcp_tool.remote_tool_name,
                        args_pretty
                    ));
                }
                let approval = PendingToolApproval {
                    approval_id: format!("appr_{}", Uuid::new_v4().simple()),
                    session_id: session_id.to_string(),
                    call,
                    reason,
                    summary,
                    unified_diff: unified_diff.clone(),
                    created_at_ms: timestamp_ms,
                    origin_from_llm,
                };
                {
                    let mut sessions = self.sessions.write();
                    let active = sessions
                        .get_mut(session_id)
                        .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
                    active
                        .pending_approvals
                        .insert(approval.approval_id.clone(), approval.clone());
                }
                self.emit(BridgeEvent::ApprovalRequested {
                    session_id: session_id.to_string(),
                    approval: approval.clone(),
                });
                Ok(PreparedToolCall::Pending(Box::new(InvokeToolResponse {
                    status: "approval_required".to_string(),
                    result: None,
                    offloaded_handle: None,
                    unified_diff,
                    approval: Some(approval),
                    continuation: None,
                })))
            }
            ExecDecision::Allow { .. } => Ok(PreparedToolCall::Execute(call)),
        }
    }

    pub(super) fn run_session_hooks(
        &self,
        session_id: &str,
        event: HookEventV1,
        tool_name: Option<&str>,
        payload: serde_json::Value,
    ) -> HookBatchReport {
        let hooks = self.extensions.read().active_hooks(event);
        if hooks.is_empty() {
            return HookBatchReport::allow_empty();
        }
        let report = run_hooks(
            &hooks,
            event,
            &self.ops.workspace_root(),
            tool_name,
            &payload,
        );
        for (ext_id, diag) in &report.degraded_extensions {
            let _ = self
                .extensions
                .write()
                .mark_hook_degraded(ext_id, diag.clone());
            self.emit(BridgeEvent::ExtensionStateChanged {
                session_id: session_id.to_string(),
                extension_id: ext_id.clone(),
                enabled: true,
                status: format!("degraded: {diag}"),
            });
        }
        for outcome in &report.outcomes {
            self.emit(BridgeEvent::HookExecuted {
                session_id: session_id.to_string(),
                extension_id: outcome.extension_id.clone(),
                event: outcome.event,
                allowed: outcome.allowed,
                detail: outcome
                    .detail
                    .clone()
                    .or_else(|| outcome.degraded_diagnostic.clone()),
            });
        }
        report
    }

    /// Returns the contract version, supported capabilities, and all loaded extensions.
    #[must_use]
    pub fn extensions_overview(&self) -> ExtensionsOverview {
        self.extensions.read().overview()
    }

    /// Returns active OS PIDs for an extension's live MCP subprocesses.
    #[must_use]
    pub fn extension_mcp_pids(&self, id: &str) -> Vec<u32> {
        self.mcp.extension_pids(id)
    }

    /// Installs a declarative v1 extension manifest (isolating invalid/incompatible entries).
    pub fn install_extension(
        &self,
        req: InstallExtensionRequest,
    ) -> Result<ExtensionRecordView, SomaError> {
        let initial = self.extensions.write().install(req)?;
        self.reconcile_mcp_runtime();
        let view = self
            .extensions
            .read()
            .record_view(&initial.id)
            .unwrap_or(initial);
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: view.enabled,
            status: format!("{:?}", view.health).to_ascii_lowercase(),
        });
        Ok(view)
    }

    /// Reloads all extensions from disk with single-point fault isolation and MCP reconciliation.
    pub fn reload_extensions(&self) -> ExtensionsOverview {
        let _ = self.extensions.write().reload();
        self.reconcile_mcp_runtime();
        let overview = self.extensions.read().overview();
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: "*".to_string(),
            enabled: true,
            status: "reloaded".to_string(),
        });
        overview
    }

    /// Enables or disables a loaded extension, allocating or tearing down its scope and MCP servers cleanly.
    pub fn toggle_extension(
        &self,
        id: &str,
        req: ToggleExtensionRequest,
    ) -> Result<ExtensionRecordView, SomaError> {
        let initial = self
            .extensions
            .write()
            .toggle(id, req.enabled, req.timestamp_ms)?;
        self.reconcile_mcp_runtime();
        let view = self
            .extensions
            .read()
            .record_view(&initial.id)
            .unwrap_or(initial);
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: view.enabled,
            status: format!("{:?}", view.health).to_ascii_lowercase(),
        });
        Ok(view)
    }

    /// Restarts a single extension's MCP subprocesses and refreshes its discovered tool catalog.
    pub fn restart_extension(
        &self,
        id: &str,
        timestamp_ms: u64,
    ) -> Result<ExtensionRecordView, SomaError> {
        let _spec = self.extensions.write().prepare_restart(id, timestamp_ms)?;
        self.mcp.shutdown_extension(id);
        self.reconcile_mcp_runtime();
        let view = self
            .extensions
            .read()
            .record_view(id)
            .ok_or_else(|| SomaError::SessionNotFound(format!("extension not found: {id}")))?;
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: view.enabled,
            status: format!("{:?}", view.health).to_ascii_lowercase(),
        });
        Ok(view)
    }

    /// Removes an extension and tears down its active scope and MCP subprocesses.
    pub fn remove_extension(&self, id: &str) -> Result<ExtensionRecordView, SomaError> {
        crate::validate_extension_id(id)?;
        if self.extensions.read().record_view(id).is_some() {
            // Stop child processes first so Windows releases current_dir handles before removal.
            self.mcp.shutdown_extension(id);
        }
        let view = self.extensions.write().remove(id)?;
        self.reconcile_mcp_runtime();
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: false,
            status: "removed".to_string(),
        });
        Ok(view)
    }

    pub(super) fn reconcile_mcp_runtime(&self) {
        let desired = self.extensions.read().active_mcp_specs();
        let failures = self.mcp.reconcile(&desired);
        let snapshots = self.mcp.runtime_snapshots();

        let mut degraded_events = Vec::new();
        {
            let mut reg = self.extensions.write();
            for (ext_id, diag) in failures {
                if let Some(view) = reg.mark_runtime_degraded(&ext_id, diag) {
                    degraded_events.push(view);
                }
            }
            reg.sync_mcp_runtime_views(&snapshots);
        }

        for view in degraded_events {
            self.emit(BridgeEvent::ExtensionStateChanged {
                session_id: "*".to_string(),
                extension_id: view.id,
                enabled: view.enabled,
                status: format!("{:?}", view.health).to_ascii_lowercase(),
            });
        }
    }

    pub(super) fn handle_mcp_degraded(&self, ext_id: &str, diagnostic: String) {
        let degraded = {
            let mut reg = self.extensions.write();
            let view = reg.mark_runtime_degraded(ext_id, diagnostic);
            reg.sync_mcp_runtime_views(&self.mcp.runtime_snapshots());
            view
        };
        if let Some(view) = degraded {
            self.emit(BridgeEvent::ExtensionStateChanged {
                session_id: "*".to_string(),
                extension_id: view.id,
                enabled: view.enabled,
                status: format!("{:?}", view.health).to_ascii_lowercase(),
            });
        }
    }

    /// Returns the currently active workspace permission rules.
    #[must_use]
    pub fn permission_rules(&self) -> WorkspacePermissionRules {
        self.ops.workspace_rules()
    }

    /// Validates, persists (`<workspace>/.soma/permissions.json`), and hot-applies permission rules.
    pub fn save_permission_rules(
        &self,
        rules: WorkspacePermissionRules,
    ) -> Result<WorkspacePermissionRules, SomaError> {
        let ws = self.ops.workspace_root();
        let soma_dir = ws.join(".soma");
        fs::create_dir_all(&soma_dir).map_err(|err| SomaError::Io(err.to_string()))?;
        let target = soma_dir.join("permissions.json");
        let tmp = soma_dir.join("permissions.json.tmp");
        let data = serde_json::to_vec_pretty(&rules)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        fs::write(&tmp, data).map_err(|err| SomaError::Io(err.to_string()))?;
        fs::rename(&tmp, &target).map_err(|err| SomaError::Io(err.to_string()))?;
        self.ops.apply_workspace_rules(rules.clone());
        Ok(rules)
    }

    /// Returns workspace git status and unified diff for review.
    pub fn workspace_diff(&self) -> Result<WorkspaceGitStatus, SomaError> {
        self.ops.git_review_diff()
    }

    /// Previews or applies explicit worktree files into the active workspace (requires `confirmed: true`).
    pub fn workspace_apply(
        &self,
        req: &ApplyWorktreeRequest,
    ) -> Result<WorkspaceActionResponse, SomaError> {
        self.ops.apply_worktree_files(req)
    }

    /// Previews or creates a local git commit (requires `confirmed: true`; never pushes).
    pub fn workspace_commit(
        &self,
        req: &GitCommitRequest,
    ) -> Result<WorkspaceActionResponse, SomaError> {
        self.ops.git_commit_confirmed(req)
    }

    /// Generates a local PR draft markdown summary without pushing.
    pub fn workspace_pr_draft(&self, req: &PrDraftRequest) -> Result<PrDraftResponse, SomaError> {
        self.ops.build_pr_draft(req)
    }
}
