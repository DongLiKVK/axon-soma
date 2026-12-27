//! Progress-aware doom-loop detection, error signatures, and turn recovery hints.

use axon_protocol::sha256_hex;

pub(super) fn tool_error_signature_hash(error: Option<&str>, preview: &str) -> String {
    let err_part = error.unwrap_or("").trim();
    let prev_trim = preview.trim();
    let mut end = prev_trim.len().min(240);
    while end > 0 && !prev_trim.is_char_boundary(end) {
        end -= 1;
    }
    let combined = format!("{err_part}\n{}", &prev_trim[..end]);
    sha256_hex(combined.as_bytes())
}

pub(super) fn invoke_result_error_sig(res: &crate::InvokeToolResponse) -> Option<String> {
    let ok = res.result.as_ref().is_some_and(|r| r.ok);
    (!ok).then(|| {
        res.result
            .as_ref()
            .map(|r| {
                let preview = r
                    .output
                    .get("preview")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                tool_error_signature_hash(r.error.as_deref(), preview)
            })
            .unwrap_or_else(|| tool_error_signature_hash(None, ""))
    })
}

pub(super) fn format_policy_denial_reason(
    reason: String,
    eff_mode: crate::ToolLoadingMode,
) -> String {
    if !reason.contains("rm -rf") {
        return reason;
    }
    if eff_mode == crate::ToolLoadingMode::Minimal {
        format!(
            "{reason} (delete specific files with 'rm -f <file>' and empty dirs with 'rmdir <dir> 2>/dev/null || true'; never delete whole dirs with 'rm -rf')"
        )
    } else {
        format!(
            "{reason} (delete specific files with 'rm -f <file>', empty dirs with 'rmdir <dir> 2>/dev/null || true', or load_tools 'remove_file')"
        )
    }
}

pub(super) fn build_denied_tool_exec(
    reason: String,
    eff_mode: crate::ToolLoadingMode,
) -> (crate::ToolExecutionOutput, Option<String>) {
    let error_msg = format_policy_denial_reason(reason, eff_mode);
    let sig = Some(tool_error_signature_hash(Some(&error_msg), ""));
    let exec = crate::ToolExecutionOutput {
        ok: false,
        output_preview: String::new(),
        offloaded_handle: None,
        unified_diff: None,
        error: Some(error_msg),
        duration_ms: 0,
        sandbox_probe: None,
    };
    (exec, sig)
}

pub(super) fn exec_output_error_sig(exec: &crate::ToolExecutionOutput) -> Option<String> {
    (!exec.ok).then(|| tool_error_signature_hash(exec.error.as_deref(), &exec.output_preview))
}

#[derive(Debug, Default)]
pub(super) struct DoomLoopGuard {
    last_key: Option<(String, String)>,
    consecutive_same: usize,
    consecutive_same_fail: usize,
    consecutive_all_fail_rounds: usize,
    last_fail_round_sig: Option<String>,
    consecutive_stalled_fail_rounds: usize,
    had_any_edit: bool,
    post_edit_cmd_spin_rounds: usize,
}

impl DoomLoopGuard {
    pub(super) fn round_hint(&self, max_rounds: usize, remaining_rounds: usize) -> Option<String> {
        if let Some(budget) = round_budget_convergence_hint(max_rounds, remaining_rounds) {
            return Some(budget);
        }
        if self.had_any_edit
            && self.post_edit_cmd_spin_rounds >= 5
            && (self.post_edit_cmd_spin_rounds - 5).is_multiple_of(3)
        {
            return Some(format!(
                "[Hint] {} consecutive post-edit command rounds without source edits; stop repeating inline probes — either fix the root cause in source files with `edit_file` (or keep reusable checks in one temp file and clean with `rm -f`), or conclude now if existing tests pass.",
                self.post_edit_cmd_spin_rounds
            ));
        }
        None
    }

    pub(super) fn record_round(
        &mut self,
        calls: &[(String, String, bool, Option<String>)],
    ) -> Option<String> {
        if calls.is_empty() {
            return None;
        }
        let has_edit_tool = calls.iter().any(|(name, _, _, _)| {
            matches!(name.as_str(), "edit_file" | "write_file" | "multi_replace")
        });
        let has_edit_ok = calls.iter().any(|(name, _, ok, _)| {
            *ok && matches!(name.as_str(), "edit_file" | "write_file" | "multi_replace")
        });
        let has_cmd = calls.iter().any(|(name, _, _, _)| name == "run_command");
        if has_edit_ok {
            self.had_any_edit = true;
        }
        if has_edit_tool {
            self.post_edit_cmd_spin_rounds = 0;
        } else if self.had_any_edit && has_cmd {
            self.post_edit_cmd_spin_rounds += 1;
        }
        let all_failed = calls.iter().all(|(_, _, ok, _)| !*ok);
        if all_failed {
            self.consecutive_all_fail_rounds += 1;
            let round_parts: Vec<String> = calls
                .iter()
                .map(|(tool_name, _, _, err_sig)| {
                    format!("{tool_name}:{}", err_sig.as_deref().unwrap_or(""))
                })
                .collect();
            let round_sig = sha256_hex(round_parts.join("|").as_bytes());
            if self.last_fail_round_sig.as_ref() == Some(&round_sig) {
                self.consecutive_stalled_fail_rounds += 1;
            } else {
                self.last_fail_round_sig = Some(round_sig);
                self.consecutive_stalled_fail_rounds = 1;
            }
        } else {
            self.consecutive_all_fail_rounds = 0;
            self.consecutive_stalled_fail_rounds = 0;
            self.last_fail_round_sig = None;
        }

        for (tool_name, args_hash, ok, _) in calls {
            let key = (tool_name.clone(), args_hash.clone());
            if self.last_key.as_ref() == Some(&key) {
                self.consecutive_same += 1;
                if !*ok {
                    self.consecutive_same_fail += 1;
                } else {
                    self.consecutive_same_fail = 0;
                }
            } else {
                self.last_key = Some(key);
                self.consecutive_same = 1;
                self.consecutive_same_fail = usize::from(!*ok);
            }

            if self.consecutive_same_fail >= 3 {
                return Some(format!(
                    "doom-loop detected: tool '{tool_name}' failed {} times consecutively with identical arguments",
                    self.consecutive_same_fail
                ));
            }
            if self.consecutive_same >= 4 {
                return Some(format!(
                    "doom-loop detected: tool '{tool_name}' repeated {} times consecutively with identical arguments",
                    self.consecutive_same
                ));
            }
        }

        if self.consecutive_stalled_fail_rounds >= 6 {
            return Some(format!(
                "doom-loop detected: {} consecutive tool rounds stalled on the same error",
                self.consecutive_stalled_fail_rounds
            ));
        }

        if self.consecutive_all_fail_rounds >= 10 {
            return Some(format!(
                "doom-loop detected: {} consecutive tool rounds failed completely",
                self.consecutive_all_fail_rounds
            ));
        }

        None
    }
}

pub(super) fn round_budget_convergence_hint(
    max_rounds: usize,
    remaining_rounds: usize,
) -> Option<String> {
    if max_rounds < 4 {
        return None;
    }
    match remaining_rounds {
        1 | 2 => Some(format!(
            "[Budget] {remaining_rounds} tool round(s) remaining before turn limit; finalize edits, remove any temporary files, and conclude."
        )),
        0 => Some(
            "[Budget] 0 tool round(s) remaining before turn limit; do not call more tools, summarize changes and conclude now."
                .to_string(),
        ),
        _ => None,
    }
}

pub(super) fn repeat_failure_recovery_hint(
    tool_name: &str,
    consecutive_failures: usize,
) -> Option<&'static str> {
    if consecutive_failures < 2 {
        return None;
    }
    match tool_name {
        "run_command" => Some(
            "[Hint] run_command failed repeatedly; inspect the error and path (use workspace-relative paths, never /tmp or $PWD in python/node/rustc) and fix the root cause instead of repeating the command.",
        ),
        "edit_file" | "multi_replace" => Some(
            "[Hint] edit failed repeatedly; re-read target lines with read_file to verify exact text/indentation, or use write_file if rewriting.",
        ),
        _ => Some(
            "[Hint] tool failed repeatedly; inspect the error above and change arguments or switch strategy instead of retrying the same call.",
        ),
    }
}

pub(super) fn tool_args_sha256(args: &serde_json::Value) -> String {
    let serialized = serde_json::to_string(args).unwrap_or_default();
    sha256_hex(serialized.as_bytes())
}
