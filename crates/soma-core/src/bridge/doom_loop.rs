//! Progress-aware doom-loop detection, error signatures, and turn recovery hints.

use std::collections::{BTreeMap, BTreeSet};

use axon_protocol::sha256_hex;

pub(super) struct RoundCallRecord {
    pub(super) tool_name: String,
    pub(super) args_hash: String,
    pub(super) ok: bool,
    pub(super) err_sig: Option<String>,
    pub(super) edit_path: Option<String>,
}

impl RoundCallRecord {
    pub(super) fn from_call(
        call: &axon_protocol::ToolCallRequest,
        args_hash: String,
        ok: bool,
        err_sig: Option<String>,
    ) -> Self {
        Self {
            edit_path: edit_target_path(&call.tool_name, &call.arguments),
            tool_name: call.tool_name.clone(),
            args_hash,
            ok,
            err_sig,
        }
    }

    pub(super) fn from_invoke(
        call: &axon_protocol::ToolCallRequest,
        args_hash: String,
        res: &crate::InvokeToolResponse,
    ) -> Self {
        let ok = res.result.as_ref().is_some_and(|r| r.ok);
        Self::from_call(call, args_hash, ok, invoke_result_error_sig(res))
    }
}

pub(super) fn edit_target_path(tool_name: &str, args: &serde_json::Value) -> Option<String> {
    if !matches!(tool_name, "edit_file" | "write_file" | "multi_replace") {
        return None;
    }
    let raw = args.get("path").and_then(|v| v.as_str()).or_else(|| {
        (tool_name == "multi_replace").then_some(())?;
        args.get("files")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|f| f.get("path"))
            .and_then(|v| v.as_str())
    })?;
    let norm = raw.trim().replace('\\', "/");
    let norm = norm.strip_prefix("./").unwrap_or(&norm);
    (!norm.is_empty()).then(|| norm.to_string())
}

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
    post_edit_total_rounds: usize,
    edit_rounds_by_path: BTreeMap<String, usize>,
    last_alternating_hint_round: Option<usize>,
}

impl DoomLoopGuard {
    pub(super) fn round_hint(
        &mut self,
        max_rounds: usize,
        remaining_rounds: usize,
    ) -> Option<String> {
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
        let hot_path = self
            .edit_rounds_by_path
            .iter()
            .max_by_key(|(_, cnt)| *cnt)
            .map(|(p, cnt)| (p.as_str(), *cnt));
        let max_path_edits = hot_path.map(|(_, cnt)| cnt).unwrap_or(0);
        let churn_triggered = self.had_any_edit
            && self.post_edit_total_rounds >= 10
            && (self.post_edit_total_rounds >= 18 || max_path_edits >= 6);
        let cadence_ok = self
            .last_alternating_hint_round
            .is_none_or(|prev| self.post_edit_total_rounds.saturating_sub(prev) >= 8);
        if churn_triggered && cadence_ok {
            self.last_alternating_hint_round = Some(self.post_edit_total_rounds);
            if let Some((path, cnt)) = hot_path
                && cnt >= 14
            {
                return Some(format!(
                    "[Warning] {} post-edit rounds ({cnt} edits to `{path}`). Incremental patching is not converging: stop tweaking `{path}`, re-read the exact task requirements and callers from scratch, question your core assumption or test expectation, and apply one clean fix — or stop and report the blocker.",
                    self.post_edit_total_rounds
                ));
            }
            let detail = match hot_path {
                Some((path, cnt)) if cnt >= 6 => format!(
                    "{} post-edit rounds ({cnt} edits to `{path}`)",
                    self.post_edit_total_rounds
                ),
                _ => format!("{} post-edit rounds", self.post_edit_total_rounds),
            };
            return Some(format!(
                "[Hint] {detail} in an edit-test loop. Pause tweaking: re-read the original task requirements and root cause, check whether a custom temporary test assertion itself has wrong expectations, and if existing tests already pass, remove temp files with `rm -f` and conclude immediately."
            ));
        }
        None
    }

    pub(super) fn record_round(&mut self, calls: &[RoundCallRecord]) -> Option<String> {
        if calls.is_empty() {
            return None;
        }
        let has_edit_tool = calls.iter().any(|c| {
            matches!(
                c.tool_name.as_str(),
                "edit_file" | "write_file" | "multi_replace"
            )
        });
        let has_edit_ok = calls.iter().any(|c| {
            c.ok && matches!(
                c.tool_name.as_str(),
                "edit_file" | "write_file" | "multi_replace"
            )
        });
        let has_cmd = calls.iter().any(|c| c.tool_name == "run_command");
        let had_edit_before = self.had_any_edit;
        if has_edit_ok {
            self.had_any_edit = true;
        }
        if had_edit_before {
            self.post_edit_total_rounds += 1;
        }
        let edited_paths: BTreeSet<&str> = calls
            .iter()
            .filter(|c| c.ok)
            .filter_map(|c| c.edit_path.as_deref())
            .collect();
        for p in edited_paths {
            *self.edit_rounds_by_path.entry(p.to_string()).or_insert(0) += 1;
        }
        if has_edit_tool {
            self.post_edit_cmd_spin_rounds = 0;
        } else if self.had_any_edit && has_cmd {
            self.post_edit_cmd_spin_rounds += 1;
        }
        let all_failed = calls.iter().all(|c| !c.ok);
        if all_failed {
            self.consecutive_all_fail_rounds += 1;
            let round_parts: Vec<String> = calls
                .iter()
                .map(|c| format!("{}:{}", c.tool_name, c.err_sig.as_deref().unwrap_or("")))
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

        for call in calls {
            let key = (call.tool_name.clone(), call.args_hash.clone());
            if self.last_key.as_ref() == Some(&key) {
                self.consecutive_same += 1;
                if !call.ok {
                    self.consecutive_same_fail += 1;
                } else {
                    self.consecutive_same_fail = 0;
                }
            } else {
                self.last_key = Some(key);
                self.consecutive_same = 1;
                self.consecutive_same_fail = usize::from(!call.ok);
            }

            if self.consecutive_same_fail >= 3 {
                return Some(format!(
                    "doom-loop detected: tool '{}' failed {} times consecutively with identical arguments",
                    call.tool_name, self.consecutive_same_fail
                ));
            }
            if self.consecutive_same >= 4 {
                return Some(format!(
                    "doom-loop detected: tool '{}' repeated {} times consecutively with identical arguments",
                    call.tool_name, self.consecutive_same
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

        if self.post_edit_total_rounds >= 45
            && let Some((path, cnt)) = self
                .edit_rounds_by_path
                .iter()
                .max_by_key(|(_, c)| *c)
                .filter(|(_, c)| **c >= 24)
        {
            return Some(format!(
                "doom-loop detected: runaway single-file churn ({cnt} edits to '{path}' across {} post-edit rounds without converging)",
                self.post_edit_total_rounds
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

#[cfg(test)]
#[path = "doom_loop_tests.rs"]
mod tests;
