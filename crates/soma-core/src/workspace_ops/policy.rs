use axon_ops_adapter::{ExecutorPolicy, PermissionMode, reject_legacy_ops_api};
use axon_protocol::{ExecDecision, ToolAccessMode, ToolCallRequest};
use serde_json::Value;
use std::fs;

use crate::SomaError;
use crate::text_match::{build_multi_hunk_unified_diff, glob_matches};

use super::file_edit::{prepare_edit_file, prepare_multi_replace};
use super::path_guard::{
    build_unified_diff, extract_multi_replace_paths, normalize_workspace_rel_for_policy,
    require_string_arg, resolve_safe_path,
};
use super::types::LocalWorkspaceOps;

impl LocalWorkspaceOps {
    /// Re-validates tool arguments against workspace path containment and sandbox Fail-Closed
    /// requirements (used after `PreToolUse` hooks rewrite arguments via `updated_arguments`).
    pub fn precheck_tool_arguments(&self, call: &ToolCallRequest) -> Result<(), SomaError> {
        let root = self.workspace_root();
        match call.tool_name.as_str() {
            "read_file" => {
                if let Some(rel) = call
                    .arguments
                    .get("path")
                    .or_else(|| call.arguments.get("file_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    resolve_safe_path(&root, rel, false)?;
                }
                if let Some(arr) = call.arguments.get("paths").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(rel) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            resolve_safe_path(&root, rel, true)?;
                        }
                    }
                }
            }
            "list_symbols" | "edit_file" | "write_file" | "remove_file" => {
                if let Some(rel) = call
                    .arguments
                    .get("path")
                    .or_else(|| call.arguments.get("file_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let allow_missing = matches!(call.tool_name.as_str(), "write_file");
                    resolve_safe_path(&root, rel, allow_missing)?;
                }
            }
            "multi_replace" => {
                for rel in extract_multi_replace_paths(&call.arguments) {
                    resolve_safe_path(&root, &rel, false)?;
                }
            }
            "list_files" | "glob_files" | "search_text" => {
                if let Some(rel) = call
                    .arguments
                    .get("path")
                    .or_else(|| call.arguments.get("dir"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    resolve_safe_path(&root, rel, false)?;
                }
            }
            "run_command" | "start_background_command" => {
                let cmd = call
                    .arguments
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if cmd.is_empty() {
                    return Err(SomaError::InvalidRequest(
                        "command argument must not be empty after hook rewrite".to_string(),
                    ));
                }
                let profile = self.sandbox_profile();
                let managed = self.managed_sandbox_config();
                let (probe, _) = crate::sandbox::probe_sandbox_with_config(profile, &managed);
                crate::sandbox::enforce_fail_closed(profile, &probe, self.sandbox_fail_closed())?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Evaluates a tool call under the given session permission mode.
    #[must_use]
    pub fn evaluate_with_mode(&self, call: &ToolCallRequest, mode: PermissionMode) -> ExecDecision {
        self.evaluate_policy_internal(call, Some(mode))
    }

    pub(super) fn evaluate_policy_internal(
        &self,
        call: &ToolCallRequest,
        mode: Option<PermissionMode>,
    ) -> ExecDecision {
        let root = self.workspace_root();
        let policy = self.policy.read();
        if call.tool_name != "multi_replace" {
            let normalized_call;
            let call_ref = if matches!(
                call.tool_name.as_str(),
                "edit_file" | "write_file" | "remove_file"
            ) && let Some(obj) = call.arguments.as_object()
            {
                let mut cloned_obj = obj.clone();
                let mut changed = false;
                for key in ["path", "file_path"] {
                    if let Some(raw) = cloned_obj.get(key).and_then(Value::as_str) {
                        let norm = normalize_workspace_rel_for_policy(&root, raw);
                        if norm != raw {
                            cloned_obj.insert(key.to_string(), Value::String(norm));
                            changed = true;
                        }
                    }
                }
                if changed {
                    normalized_call = ToolCallRequest {
                        call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        arguments: Value::Object(cloned_obj),
                        access_mode: call.access_mode,
                        timeout_ms: call.timeout_ms,
                    };
                    &normalized_call
                } else {
                    call
                }
            } else {
                call
            };
            return match mode {
                Some(m) => policy.evaluate_with_mode(call_ref, m),
                None => policy.evaluate(call_ref),
            };
        }

        if let Err(err) = reject_legacy_ops_api(&call.tool_name) {
            return ExecDecision::Deny {
                reason: err.to_string(),
            };
        }

        let probe_no_path = ToolCallRequest {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments: Value::Object(serde_json::Map::new()),
            access_mode: call.access_mode,
            timeout_ms: call.timeout_ms,
        };
        let base_decision = match mode {
            Some(m) => policy.evaluate_with_mode(&probe_no_path, m),
            None => policy.evaluate(&probe_no_path),
        };
        if matches!(base_decision, ExecDecision::Deny { .. }) {
            return base_decision;
        }

        let rules = policy.workspace_rules();
        let target_paths: Vec<String> = extract_multi_replace_paths(&call.arguments)
            .into_iter()
            .map(|p| normalize_workspace_rel_for_policy(&root, &p))
            .collect();
        for path in &target_paths {
            if let Some(glob) = rules
                .deny_write_globs
                .iter()
                .find(|pattern| glob_matches(pattern, path))
            {
                return ExecDecision::Deny {
                    reason: format!("write path '{path}' is denied by workspace glob '{glob}'"),
                };
            }
        }

        if rules.allow_tools.iter().any(|t| t.trim() == call.tool_name) {
            return ExecDecision::Allow {
                reason: format!("tool '{}' is explicitly allowed", call.tool_name),
            };
        }

        if !target_paths.is_empty()
            && !rules.allow_write_globs.is_empty()
            && target_paths.iter().all(|path| {
                rules
                    .allow_write_globs
                    .iter()
                    .any(|pattern| glob_matches(pattern, path))
            })
        {
            return ExecDecision::Allow {
                reason: "all multi_replace paths are explicitly allowed by workspace globs"
                    .to_string(),
            };
        }

        if let Some(m @ (PermissionMode::AutoEdit | PermissionMode::FullAuto)) = mode
            && call.access_mode == ToolAccessMode::Mutating
        {
            return ExecDecision::Allow {
                reason: format!("file edit auto-approved under {} mode", m.as_str()),
            };
        }

        base_decision
    }

    /// Computes a human-reviewable preview (unified diff or command block) prior to execution.
    pub fn preview_call(&self, call: &ToolCallRequest) -> Result<Option<String>, SomaError> {
        let root = self.workspace_root();
        match call.tool_name.as_str() {
            "edit_file" => {
                let prepared = prepare_edit_file(&root, &call.arguments)?;
                Ok(Some(build_multi_hunk_unified_diff(
                    &prepared.rel,
                    &prepared.old_text,
                    &prepared.new_text,
                    3,
                )))
            }
            "multi_replace" => {
                let prepared = prepare_multi_replace(&root, &call.arguments)?;
                let diffs: Vec<String> = prepared
                    .iter()
                    .map(|p| build_multi_hunk_unified_diff(&p.rel, &p.old_text, &p.new_text, 3))
                    .filter(|d| !d.is_empty())
                    .collect();
                Ok(Some(diffs.join("\n")))
            }
            "write_file" => {
                let rel = require_string_arg(&call.arguments, "path")?;
                let content = require_string_arg(&call.arguments, "content")?;
                let target = resolve_safe_path(&root, &rel, true)?;
                let old_text = if target.is_file() {
                    fs::read_to_string(&target).unwrap_or_default()
                } else {
                    String::new()
                };
                Ok(Some(build_unified_diff(&rel, &old_text, &content)))
            }
            "run_command" => {
                let cmd = require_string_arg(&call.arguments, "command")?;
                Ok(Some(format!(
                    "--- cwd: {}\n+++ command\n@@ exec @@\n+{cmd}",
                    root.display()
                )))
            }
            _ => Ok(None),
        }
    }
}
