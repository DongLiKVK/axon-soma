use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use axon_gateway::CancelToken;
use axon_observability::{TraceEventKind, TraceLevel, TraceSink};
use axon_ops_adapter::is_safe_auto_command;
use axon_protocol::{ExecDecision, ToolCallRequest, ToolCallResult};
use axon_session::RolloutEvent;
use uuid::Uuid;

use super::SessionBridge;
use super::session_ops::validate_session_id;
use crate::text_match::glob_matches;
use crate::{
    ApplyWorktreeRequest, ApprovalScope, BridgeEvent, ExtensionRecordView, ExtensionsOverview,
    GitCommitRequest, HookBatchReport, HookDecision, HookEventV1, InstallExtensionRequest,
    InvokeToolResponse, MAX_ALLOWED_AUTO_TOOL_ROUNDS, PendingToolApproval, PermissionMode,
    PrDraftRequest, PrDraftResponse, ResolveApprovalRequest, SandboxProfile, SomaError,
    ToggleExtensionRequest, WorkspaceActionResponse, WorkspaceGitStatus, WorkspacePermissionRules,
    resolve_safe_path, run_hooks, sandbox,
};

pub(super) enum PreparedToolCall {
    Pending(Box<InvokeToolResponse>),
    Execute {
        call: ToolCallRequest,
        wrapper: Option<String>,
    },
}

/// Unwraps `invoke_tool(name, arguments)` BEFORE policy evaluation so every target tool
/// is strictly checked against access_mode, deny rules, owned_files, hooks, and approvals.
pub(super) fn unwrap_invoke_tool_call(
    call: ToolCallRequest,
) -> Result<(ToolCallRequest, Option<String>), SomaError> {
    if call.tool_name != "invoke_tool" {
        return Ok((call, None));
    }
    let Some(target_name) = call
        .arguments
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(SomaError::InvalidRequest(
            "invoke_tool requires a non-empty string 'name'".to_string(),
        ));
    };
    if target_name == "invoke_tool" {
        return Err(SomaError::InvalidRequest(
            "invoke_tool cannot recursively call itself".to_string(),
        ));
    }
    let target_args = match call.arguments.get("arguments") {
        None | Some(serde_json::Value::Null) => serde_json::json!({}),
        Some(val) if val.is_object() => val.clone(),
        Some(serde_json::Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                serde_json::json!({})
            } else {
                let parsed: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
                    SomaError::InvalidRequest(format!(
                        "invoke_tool 'arguments' string must be valid JSON object: {err}"
                    ))
                })?;
                if !parsed.is_object() {
                    return Err(SomaError::InvalidRequest(
                        "invoke_tool 'arguments' must be a JSON object".to_string(),
                    ));
                }
                parsed
            }
        }
        Some(_) => {
            return Err(SomaError::InvalidRequest(
                "invoke_tool 'arguments' must be a JSON object".to_string(),
            ));
        }
    };
    Ok((
        ToolCallRequest {
            call_id: call.call_id,
            tool_name: target_name.to_string(),
            arguments: target_args,
            access_mode: call.access_mode,
            timeout_ms: call.timeout_ms,
        },
        Some("invoke_tool".to_string()),
    ))
}

/// In-memory session-scoped approval grant derived from a user's `ApprovalScope::Session` approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionApprovalGrant {
    CommandPrefix { tool_name: String, prefix: String },
    WritePathGlob { tool_name: String, glob: String },
    ExactTool { tool_name: String },
}

impl SessionApprovalGrant {
    pub(super) fn matches(&self, call: &ToolCallRequest) -> bool {
        match self {
            Self::CommandPrefix { tool_name, prefix } => {
                if call.tool_name != *tool_name {
                    return false;
                }
                call.arguments
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|cmd| is_safe_auto_command(cmd, std::slice::from_ref(prefix)))
            }
            Self::WritePathGlob { tool_name, glob } => {
                if call.tool_name != *tool_name {
                    return false;
                }
                let paths = extract_call_write_paths(&call.arguments);
                !paths.is_empty() && paths.iter().all(|p| glob_matches(glob, p))
            }
            Self::ExactTool { tool_name } => call.tool_name == *tool_name,
        }
    }
}

#[derive(Debug, Clone)]
enum LearnedRule {
    CommandPrefix { tool_name: String, prefix: String },
    WritePathGlob { tool_name: String, glob: String },
    ExactTool { tool_name: String },
}

impl LearnedRule {
    fn to_session_grant(&self) -> SessionApprovalGrant {
        match self {
            Self::CommandPrefix { tool_name, prefix } => SessionApprovalGrant::CommandPrefix {
                tool_name: tool_name.clone(),
                prefix: prefix.clone(),
            },
            Self::WritePathGlob { tool_name, glob } => SessionApprovalGrant::WritePathGlob {
                tool_name: tool_name.clone(),
                glob: glob.clone(),
            },
            Self::ExactTool { tool_name } => SessionApprovalGrant::ExactTool {
                tool_name: tool_name.clone(),
            },
        }
    }

    fn apply_to_workspace_rules(&self, rules: &mut WorkspacePermissionRules) {
        match self {
            Self::CommandPrefix { prefix, .. } => {
                if !rules
                    .allow_command_prefixes
                    .iter()
                    .any(|existing| existing == prefix)
                {
                    rules.allow_command_prefixes.push(prefix.clone());
                }
            }
            Self::WritePathGlob { glob, .. } => {
                if !rules
                    .allow_write_globs
                    .iter()
                    .any(|existing| existing == glob)
                {
                    rules.allow_write_globs.push(glob.clone());
                }
            }
            Self::ExactTool { tool_name } => {
                if !rules
                    .allow_tools
                    .iter()
                    .any(|existing| existing == tool_name)
                {
                    rules.allow_tools.push(tool_name.clone());
                }
            }
        }
    }
}

const DANGEROUS_RULE_EXECUTABLES: &[&str] = &[
    "rm",
    "del",
    "erase",
    "rmdir",
    "rd",
    "sudo",
    "su",
    "doas",
    "chmod",
    "chown",
    "mkfs",
    "dd",
    "fdisk",
    "parted",
    "format",
    "shutdown",
    "reboot",
    "curl",
    "wget",
    "iwr",
    "irm",
    "invoke-webrequest",
    "invoke-restmethod",
    "ssh",
    "scp",
    "bash",
    "sh",
    "zsh",
    "dash",
    "cmd",
    "cmd.exe",
    "pwsh",
    "pwsh.exe",
    "powershell",
    "powershell.exe",
    "eval",
    "exec",
    "python",
    "python3",
    "node",
    "perl",
    "ruby",
];

fn extract_call_write_paths(args: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(p) = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(p.replace('\\', "/"));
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
                out.push(p.replace('\\', "/"));
            }
        }
    }
    out
}

fn is_broad_wildcard(pattern: &str) -> bool {
    let norm = pattern.trim().replace('\\', "/");
    norm.is_empty()
        || matches!(norm.as_str(), "*" | "**" | "**/*" | "." | "./*" | "./**")
        || norm.starts_with('*')
}

fn derive_safe_rule(
    workspace_root: &Path,
    call: &ToolCallRequest,
    existing_rules: &WorkspacePermissionRules,
) -> Result<LearnedRule, SomaError> {
    match call.tool_name.as_str() {
        "run_command" | "start_background_command" => {
            let cmd = call
                .arguments
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if cmd.is_empty() {
                return Err(SomaError::InvalidRequest(
                    "cannot derive approval rule from empty command".to_string(),
                ));
            }
            if cmd.contains(['|', '&', ';', '>', '<', '`', '$', '\n', '\r', '\0']) {
                return Err(SomaError::InvalidRequest(
                    "refusing to persist approval rule for chained or shell-interpolated command"
                        .to_string(),
                ));
            }
            sandbox::validate_command_policy(
                workspace_root,
                cmd,
                SandboxProfile::WorkspaceStandard,
            )
            .map_err(|err| {
                SomaError::InvalidRequest(format!(
                    "refusing to persist approval rule for unsafe command: {err}"
                ))
            })?;

            let tokens: Vec<&str> = cmd.split_whitespace().collect();
            let first = tokens.first().copied().unwrap_or("");
            let first_lower = first.to_ascii_lowercase();
            if first.is_empty()
                || first.contains('*')
                || DANGEROUS_RULE_EXECUTABLES.contains(&first_lower.as_str())
            {
                return Err(SomaError::InvalidRequest(format!(
                    "refusing to persist broad or dangerous command rule for '{first}'"
                )));
            }
            if first_lower == "git"
                && let Some(sub) = tokens.get(1).map(|s| s.to_ascii_lowercase())
                && matches!(sub.as_str(), "push" | "reset" | "clean" | "rebase")
            {
                return Err(SomaError::InvalidRequest(format!(
                    "refusing to persist approval rule for mutating git subcommand 'git {sub}'"
                )));
            }

            let prefix = if let Some(second) = tokens.get(1)
                && !second.starts_with('-')
                && !second.contains('*')
                && !second.contains('/')
                && !second.contains('\\')
            {
                format!("{first} {second}")
            } else {
                first.to_string()
            };
            if is_broad_wildcard(&prefix) {
                return Err(SomaError::InvalidRequest(
                    "refusing to persist wildcard command rule".to_string(),
                ));
            }
            if existing_rules.deny_command_prefixes.iter().any(|deny| {
                prefix
                    .to_ascii_lowercase()
                    .starts_with(&deny.to_ascii_lowercase())
            }) {
                return Err(SomaError::InvalidRequest(format!(
                    "refusing to allow command prefix '{prefix}' that overlaps a deny rule"
                )));
            }
            Ok(LearnedRule::CommandPrefix {
                tool_name: call.tool_name.clone(),
                prefix,
            })
        }
        "edit_file" | "write_file" | "multi_replace" => {
            let paths = extract_call_write_paths(&call.arguments);
            if paths.is_empty() {
                return Err(SomaError::InvalidRequest(
                    "cannot derive write approval rule without target path".to_string(),
                ));
            }
            let mut norm_paths = Vec::with_capacity(paths.len());
            for rel in &paths {
                let _ = resolve_safe_path(workspace_root, rel, true)?;
                let norm =
                    crate::workspace_ops::normalize_workspace_rel_for_policy(workspace_root, rel);
                if existing_rules
                    .deny_write_globs
                    .iter()
                    .any(|g| glob_matches(g, &norm))
                {
                    return Err(SomaError::InvalidRequest(format!(
                        "refusing to allow write path '{rel}' matching deny_write_globs"
                    )));
                }
                norm_paths.push(norm);
            }
            let first_rel = &norm_paths[0];
            let glob = match first_rel.rsplit_once('/') {
                Some((dir, _)) if !dir.trim().is_empty() && dir != "." => {
                    format!("{dir}/*")
                }
                _ => first_rel.clone(),
            };
            if is_broad_wildcard(&glob) {
                return Err(SomaError::InvalidRequest(format!(
                    "refusing to persist overly broad write glob '{glob}'"
                )));
            }
            Ok(LearnedRule::WritePathGlob {
                tool_name: call.tool_name.clone(),
                glob,
            })
        }
        other => {
            if is_broad_wildcard(other) {
                return Err(SomaError::InvalidRequest(
                    "refusing to persist wildcard tool rule".to_string(),
                ));
            }
            Ok(LearnedRule::ExactTool {
                tool_name: other.to_string(),
            })
        }
    }
}

fn scope_as_str(scope: ApprovalScope) -> &'static str {
    match scope {
        ApprovalScope::Once => "once",
        ApprovalScope::Session => "session",
        ApprovalScope::AlwaysRule => "always_rule",
    }
}

fn rule_source_for_scope(scope: ApprovalScope) -> &'static str {
    match scope {
        ApprovalScope::Once => "once",
        ApprovalScope::Session => "session_grant",
        ApprovalScope::AlwaysRule => "workspace_rule",
    }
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

        // Peek first so a rejected AlwaysRule/Session grant leaves the approval pending cleanly.
        let pending_copy = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active
                .pending_approvals
                .get(approval_id)
                .cloned()
                .ok_or_else(|| {
                    SomaError::SessionNotFound(format!("approval not found: {approval_id}"))
                })?
        };

        let learned_rule = if req.approve && req.scope != ApprovalScope::Once {
            let existing = self.ops.workspace_rules();
            let rule = derive_safe_rule(&self.ops.workspace_root(), &pending_copy.call, &existing)?;
            if req.scope == ApprovalScope::AlwaysRule {
                let mut updated = existing;
                rule.apply_to_workspace_rules(&mut updated);
                let _ = self.save_permission_rules(updated)?;
            }
            Some(rule)
        } else {
            None
        };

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
            if let Some(ref rule) = learned_rule
                && req.scope == ApprovalScope::Session
            {
                let grant = rule.to_session_grant();
                if !active.session_grants.contains(&grant) {
                    active.session_grants.push(grant);
                }
            }
            let mut fields = BTreeMap::new();
            fields.insert(
                "approval_id".to_string(),
                serde_json::Value::String(approval_id.to_string()),
            );
            fields.insert(
                "tool_name".to_string(),
                serde_json::Value::String(found.call.tool_name.clone()),
            );
            fields.insert("approved".to_string(), serde_json::Value::Bool(req.approve));
            fields.insert(
                "scope".to_string(),
                serde_json::Value::String(scope_as_str(req.scope).to_string()),
            );
            fields.insert(
                "rule_source".to_string(),
                serde_json::Value::String(rule_source_for_scope(req.scope).to_string()),
            );
            active.trace.emit(
                TraceLevel::Info,
                req.timestamp_ms,
                TraceEventKind::Custom {
                    name: "approval.resolved".to_string(),
                    fields,
                },
            )?;
            let turn_idx = active.turn_count();
            let remaining = !active.pending_approvals.is_empty();
            (found, turn_idx, remaining)
        };

        self.emit(BridgeEvent::ApprovalResolved {
            session_id: session_id.to_string(),
            approval_id: approval_id.to_string(),
            approved: req.approve,
            scope: req.scope,
            reason: req.reason.clone(),
        });

        let cancel = CancelToken::new();
        let _cancel_guard = self.register_active_cancel(session_id, cancel.clone());

        let mut response = if !req.approve {
            let reject_msg = req.reason.unwrap_or_else(|| "rejected by user".to_string());
            let recorded_name = approval
                .wrapper_tool_name
                .clone()
                .unwrap_or_else(|| approval.call.tool_name.clone());
            let output_val = if approval.wrapper_tool_name.is_some() {
                serde_json::json!({ "rejected": true, "invoked_tool": approval.call.tool_name })
            } else {
                serde_json::json!({ "rejected": true })
            };
            let result = ToolCallResult {
                call_id: approval.call.call_id.clone(),
                tool_name: recorded_name,
                ok: false,
                output: output_val,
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
            self.execute_and_record_tool_async_with_wrapper(
                session_id,
                turn_index,
                approval.call.clone(),
                approval.wrapper_tool_name.as_deref(),
                req.timestamp_ms,
                Some(&cancel),
                None,
                None,
            )
            .await?
        };

        let want_continue = req.continue_turn.unwrap_or(approval.origin_from_llm);
        if want_continue && !has_remaining_approvals && self.has_any_model_route() {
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
                    None,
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
        call: ToolCallRequest,
        origin_from_llm: bool,
        timestamp_ms: u64,
    ) -> Result<PreparedToolCall, SomaError> {
        let (mut call, wrapper_tool_name) = unwrap_invoke_tool_call(call)?;
        call.access_mode = self.lookup_tool_access_mode(&call.tool_name)?;
        let (stored_mode, plan_restricts, session_grants) = {
            let sessions = self.sessions.read();
            sessions.get(session_id).map_or(
                (PermissionMode::SafeAuto, false, Vec::new()),
                |active| {
                    (
                        active.permission_mode,
                        active.plan_state.restricts_mutations(),
                        active.session_grants.clone(),
                    )
                },
            )
        };
        let permission_mode = if plan_restricts {
            PermissionMode::PlanOnly
        } else {
            stored_mode
        };
        let mut decision = self.ops.evaluate_with_mode(&call, permission_mode);
        let ws_root = self.ops.workspace_root();
        // Hard owned_files boundary enforcement for local writer subagents:
        // cannot be bypassed even under PermissionMode::AutoEdit or session approvals.
        if !matches!(decision, ExecDecision::Deny { .. })
            && let Some(ref allowed_paths) = *self.owned_files_allowlist.read()
            && let Some(violated) = check_owned_files_violation(&ws_root, &call, allowed_paths)
        {
            decision = ExecDecision::Deny {
                reason: format!(
                    "subagent write to '{violated}' forbidden outside owned_files boundary"
                ),
            };
        }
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
            } else if let Some(updated_args) = report.updated_arguments {
                call.arguments = updated_args;
                // Mandatory security re-validation after PreToolUse argument rewrite:
                // hooks may NEVER bypass permission policy, deny rules, path containment,
                // owned_files boundary, or OS sandbox Fail-Closed requirements via updated_arguments.
                decision = self.ops.evaluate_with_mode(&call, permission_mode);
                if !matches!(decision, ExecDecision::Deny { .. })
                    && let Some(ref allowed_paths) = *self.owned_files_allowlist.read()
                    && let Some(violated) =
                        check_owned_files_violation(&ws_root, &call, allowed_paths)
                {
                    decision = ExecDecision::Deny {
                        reason: format!(
                            "hook-rewritten write to '{violated}' forbidden outside owned_files boundary"
                        ),
                    };
                }
                if !matches!(decision, ExecDecision::Deny { .. })
                    && let Err(precheck_err) = self.ops.precheck_tool_arguments(&call)
                {
                    decision = ExecDecision::Deny {
                        reason: format!(
                            "hook-rewritten arguments rejected by safety precheck: {precheck_err}"
                        ),
                    };
                }
            }
        }
        // Apply session grants ONLY after PreToolUse re-validation and ONLY when policy
        // returned PromptUser (never overrides explicit Deny or PlanOnly restrictions).
        let mut rule_source: Option<&'static str> = None;
        match &mut decision {
            ExecDecision::PromptUser { .. } if !plan_restricts => {
                if session_grants.iter().any(|grant| grant.matches(&call)) {
                    decision = ExecDecision::Allow {
                        reason: "auto-approved by session grant [rule_source=session_grant]"
                            .to_string(),
                    };
                    rule_source = Some("session_grant");
                }
            }
            ExecDecision::Allow { reason }
                if reason.contains("workspace") || reason.contains("explicitly allowed") =>
            {
                if !reason.contains("rule_source=") {
                    reason.push_str(" [rule_source=workspace_rule]");
                }
                rule_source = Some("workspace_rule");
            }
            _ => {}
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
            if let Some(src) = rule_source {
                let mut fields = BTreeMap::new();
                fields.insert(
                    "tool_name".to_string(),
                    serde_json::Value::String(call.tool_name.clone()),
                );
                fields.insert(
                    "rule_source".to_string(),
                    serde_json::Value::String(src.to_string()),
                );
                active.trace.emit(
                    TraceLevel::Info,
                    timestamp_ms,
                    TraceEventKind::Custom {
                        name: "approval.auto_allowed".to_string(),
                        fields,
                    },
                )?;
            }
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
                    wrapper_tool_name,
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
                self.emit_notification(
                    session_id,
                    "approval_requested",
                    &format!("Approval required for tool '{}'", approval.call.tool_name),
                );
                Ok(PreparedToolCall::Pending(Box::new(InvokeToolResponse {
                    status: "approval_required".to_string(),
                    result: None,
                    offloaded_handle: None,
                    unified_diff,
                    approval: Some(approval),
                    continuation: None,
                })))
            }
            ExecDecision::Allow { .. } => Ok(PreparedToolCall::Execute {
                call,
                wrapper: wrapper_tool_name,
            }),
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
        if !report.additional_contexts.is_empty() {
            let mut sessions = self.sessions.write();
            if let Some(active) = sessions.get_mut(session_id) {
                for (ext_id, ctx) in &report.additional_contexts {
                    if active.pending_hook_contexts.len() >= super::MAX_PENDING_HOOK_CONTEXTS {
                        active.pending_hook_contexts.remove(0);
                    }
                    active
                        .pending_hook_contexts
                        .push((ext_id.clone(), ctx.clone()));
                }
            }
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

    /// Fires a `hooks.v2` `Notification` event and broadcasts a `BridgeEvent::Notification`.
    pub fn emit_notification(&self, session_id: &str, kind: &str, message: &str) {
        self.emit(BridgeEvent::Notification {
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            message: message.to_string(),
        });
        let _ = self.run_session_hooks(
            session_id,
            HookEventV1::Notification,
            None,
            serde_json::json!({
                "event": "notification",
                "session_id": session_id,
                "kind": kind,
                "message": message,
            }),
        );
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

    /// Hot-applies permission rules in memory ONLY (does not write `.soma/permissions.json`).
    pub fn apply_runtime_permission_rules(&self, rules: WorkspacePermissionRules) {
        self.ops.apply_workspace_rules(rules);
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
        let tmp = soma_dir.join(format!(".permissions.json.tmp.{}", Uuid::new_v4().simple()));
        let data = serde_json::to_vec_pretty(&rules)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        fs::write(&tmp, data).map_err(|err| SomaError::Io(err.to_string()))?;
        if let Err(err) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(SomaError::Io(err.to_string()));
        }
        self.ops.apply_workspace_rules(rules.clone());
        Ok(rules)
    }

    /// Returns workspace git status and unified diff for review.
    pub fn workspace_diff(&self) -> Result<WorkspaceGitStatus, SomaError> {
        self.ops.git_review_diff()
    }

    /// Scans the active workspace root for `@` file autocomplete matches.
    pub fn workspace_files(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<crate::WorkspaceFilesResponse, SomaError> {
        let ov = self.tools_overview()?;
        let root_path = std::path::PathBuf::from(&ov.workspace_root);
        let (files, truncated) =
            crate::collect_workspace_files(&root_path, query, limit.clamp(1, 50));
        Ok(crate::WorkspaceFilesResponse {
            workspace_root: ov.workspace_root,
            files,
            truncated,
        })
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

fn check_owned_files_violation(
    workspace_root: &Path,
    call: &ToolCallRequest,
    allowed: &[String],
) -> Option<String> {
    if !matches!(
        call.tool_name.as_str(),
        "write_file" | "edit_file" | "multi_replace"
    ) {
        return None;
    }
    let mut paths = Vec::new();
    if let Some(p) = call
        .arguments
        .get("path")
        .or_else(|| call.arguments.get("file_path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        paths.push(crate::workspace_ops::normalize_workspace_rel_for_policy(
            workspace_root,
            p,
        ));
    }
    if call.tool_name == "multi_replace"
        && let Some(files) = call
            .arguments
            .get("files")
            .and_then(serde_json::Value::as_array)
    {
        for item in files {
            if let Some(p) = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(crate::workspace_ops::normalize_workspace_rel_for_policy(
                    workspace_root,
                    p,
                ));
            }
        }
    }
    for path in paths {
        let rel = path.trim_start_matches("./");
        let ok = allowed.iter().any(|pat| {
            let np = pat.trim_start_matches("./");
            np == rel || crate::text_match::glob_matches(np, rel)
        });
        if !ok {
            return Some(path);
        }
    }
    None
}
