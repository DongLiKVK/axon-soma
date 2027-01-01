use std::time::Instant;

use axon_ops_adapter::{ResultStore, reject_legacy_ops_api};
use axon_protocol::ToolCallRequest;

use crate::SomaError;

use super::command_exec::exec_run_command;
use super::file_edit::{exec_edit_file, exec_multi_replace, exec_remove_file, exec_write_file};
use super::file_read::exec_read_file;
use super::listing::{exec_glob_files, exec_list_files};
use super::search::exec_search_text;
use super::symbols::exec_list_symbols;
use super::truncation::{inline_budget_for_call, truncate_head_tail, truncate_on_line_boundary};
use super::types::{CommandChunkFn, LocalWorkspaceOps, ToolExecutionOutput};

impl LocalWorkspaceOps {
    /// Executes a single validated/approved tool call with bounded inline preview and offload store.
    pub fn execute_single_approved(
        &self,
        call: &ToolCallRequest,
        inline_byte_budget: usize,
    ) -> Result<ToolExecutionOutput, SomaError> {
        self.execute_single_approved_with_hooks(call, inline_byte_budget, None, None)
    }

    /// Executes a single validated/approved tool call with optional cancellation and streaming chunk hooks.
    pub fn execute_single_approved_with_hooks(
        &self,
        call: &ToolCallRequest,
        inline_byte_budget: usize,
        cancel: Option<&axon_gateway::CancelToken>,
        on_chunk: Option<&CommandChunkFn>,
    ) -> Result<ToolExecutionOutput, SomaError> {
        self.execute_single_approved_with_options(call, inline_byte_budget, cancel, on_chunk, None)
    }

    /// Executes a single validated/approved tool call with optional cancellation, streaming chunk
    /// hooks, and enclosing turn deadline for dynamic `run_command` timeout clamping.
    pub fn execute_single_approved_with_options(
        &self,
        call: &ToolCallRequest,
        inline_byte_budget: usize,
        cancel: Option<&axon_gateway::CancelToken>,
        on_chunk: Option<&CommandChunkFn>,
        turn_deadline: Option<Instant>,
    ) -> Result<ToolExecutionOutput, SomaError> {
        self.execute_bound_call(
            call,
            None,
            inline_byte_budget,
            cancel,
            on_chunk,
            turn_deadline,
        )
    }

    /// Full-auto grants are scoped to the evaluated workspace, including after queueing.
    pub(crate) fn execute_bound_call(
        &self,
        call: &ToolCallRequest,
        auto_root: Option<&std::path::Path>,
        inline_byte_budget: usize,
        cancel: Option<&axon_gateway::CancelToken>,
        on_chunk: Option<&CommandChunkFn>,
        turn_deadline: Option<Instant>,
    ) -> Result<ToolExecutionOutput, SomaError> {
        reject_legacy_ops_api(&call.tool_name)
            .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
        let started = Instant::now();
        let root = self.workspace_root();
        if auto_root.is_some_and(|expected| expected != root) {
            return Err(SomaError::InvalidRequest(
                "full_auto workspace changed before execution".into(),
            ));
        }

        let (ok, raw_output, unified_diff, error, sandbox_probe) = match call.tool_name.as_str() {
            "list_files" => match exec_list_files(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "read_file" => match exec_read_file(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "search_text" => match exec_search_text(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "glob_files" => match exec_glob_files(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "git_status" => match self.exec_git_status() {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "git_diff" => match self.exec_git_diff(&call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "list_symbols" => match exec_list_symbols(&root, &call.arguments) {
                Ok(text) => (true, text, None, None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "edit_file" => match exec_edit_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "multi_replace" => match exec_multi_replace(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "write_file" => match exec_write_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "remove_file" => match exec_remove_file(&root, &call.arguments) {
                Ok((summary, diff)) => (true, summary, Some(diff), None, None),
                Err(err) => (false, String::new(), None, Some(err.to_string()), None),
            },
            "run_command" => {
                use crate::sandbox::SandboxProfile;
                let (profile, fail_closed) = if auto_root.is_some() {
                    // Standard may fall back to an ordinary shell on daemon/ACL failure.
                    // Never take that path for a command granted by full_auto.
                    match self.sandbox_profile() {
                        SandboxProfile::Off => {
                            return Err(SomaError::InvalidRequest(
                                "full_auto requires an enabled kernel sandbox".into(),
                            ));
                        }
                        SandboxProfile::ContainerStrict => (SandboxProfile::ContainerStrict, true),
                        _ => (SandboxProfile::WorkspaceStrict, true),
                    }
                } else {
                    (self.sandbox_profile(), self.sandbox_fail_closed())
                };
                let managed = self.managed_sandbox_config();
                match exec_run_command(
                    &root,
                    &call.arguments,
                    profile,
                    fail_closed,
                    &managed,
                    cancel,
                    on_chunk,
                    turn_deadline,
                ) {
                    Ok((cmd_ok, text, cmd_err, probe)) => {
                        (cmd_ok, text, None, cmd_err, Some(probe))
                    }
                    Err(err) => (false, String::new(), None, Some(err.to_string()), None),
                }
            }
            name @ ("delegate_subagent"
            | "subagent_status"
            | "wait_subagent"
            | "review_subagent_diff"
            | "axon_mission"
            | "axon_mission_watch"
            | "load_skill"
            | "web_fetch"
            | "start_background_command"
            | "background_command_status"
            | "stop_background_command"
            | "todo_write"
            | "ask_user"
            | "lsp_diagnostics"
            | "lsp_definition"
            | "lsp_references"
            | "enter_plan_mode"
            | "submit_plan"
            | "plan_validate_dag"
            | "race_worktree_candidates"
            | "invoke_tool") => (
                false,
                String::new(),
                None,
                Some(format!("{name} is handled by SessionBridge")),
                None,
            ),
            other => (
                false,
                String::new(),
                None,
                Some(format!("unknown workspace tool: {other}")),
                None,
            ),
        };

        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let budget = if inline_byte_budget == 0 {
            inline_budget_for_call(call)
        } else {
            inline_byte_budget
        };

        let (output_preview, offloaded_handle) = if raw_output.len() > budget {
            let handle = self
                .put(raw_output.clone())
                .map_err(|err| SomaError::Io(err.to_string()))?;
            let preview = match call.tool_name.as_str() {
                "run_command" => truncate_head_tail(&raw_output, budget, &handle.id),
                "read_file" | "search_text" | "glob_files" => {
                    truncate_on_line_boundary(&raw_output, budget, &handle.id)
                }
                _ => self
                    .preview(&handle, budget)
                    .map_err(|err| SomaError::Io(err.to_string()))?,
            };
            (preview, Some(handle))
        } else {
            (raw_output, None)
        };

        Ok(ToolExecutionOutput {
            ok,
            output_preview,
            offloaded_handle,
            unified_diff,
            error,
            duration_ms,
            sandbox_probe,
        })
    }
}
