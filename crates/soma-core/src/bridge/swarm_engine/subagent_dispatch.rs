use super::super::SessionBridge;
use super::super::{MAX_SUBAGENT_DEPTH, SubagentExecutionMode, TrackedSubagentJob};
use super::dispatch_enrichment::{
    DEFAULT_LESSON_MAX_BYTES, ParsedDispatchOptions, build_enriched_subagent_prompt,
    build_lesson_recall_query, parse_dispatch_options,
};
use super::mission_tool::tool_err;
use crate::{AxonDispatchParams, SomaError, ToolExecutionOutput};

fn attach_dispatch_audit(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    opts: &ParsedDispatchOptions,
    injected_lesson_ids: &[String],
) {
    obj.insert(
        "injected_lesson_ids".to_string(),
        serde_json::json!(injected_lesson_ids),
    );
    if let Some(cmd) = &opts.verify_command {
        obj.insert("verify_command".to_string(), serde_json::json!(cmd));
    }
    if let Some(race) = opts.race {
        obj.insert("race".to_string(), serde_json::json!(race));
    }
    if let Some(ms) = opts.hedge_after_ms {
        obj.insert("hedge_after_ms".to_string(), serde_json::json!(ms));
    }
    if !opts.context_symbols.is_empty() {
        obj.insert(
            "context_symbols_count".to_string(),
            serde_json::json!(opts.context_symbols.len()),
        );
    }
}

type BoxedToolExecFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ToolExecutionOutput, SomaError>> + Send + 'a>,
>;

impl SessionBridge {
    /// Returns a snapshot of the HarnessTax subagent budget guard.
    #[must_use]
    pub fn subagent_budget_snapshot(&self) -> crate::SubagentBudgetSnapshot {
        self.subagent_guard.read().snapshot()
    }

    /// Replaces the subagent budget guard configuration (preserving current policy guardrails).
    pub fn set_subagent_budget_config(&self, config: crate::SubagentBudgetConfig) {
        *self.subagent_guard.write() = crate::SubagentBudgetGuard::new(config);
    }

    /// Lists all tracked local and remote delegated subagent jobs.
    #[must_use]
    pub fn list_subagent_jobs(&self) -> Vec<TrackedSubagentJob> {
        self.subagent_jobs.read().values().cloned().collect()
    }

    pub(in crate::bridge) fn execute_async_subagent_tool<'a>(
        &'a self,
        session_id: &'a str,
        call: &'a axon_protocol::ToolCallRequest,
    ) -> Option<BoxedToolExecFuture<'a>> {
        match call.tool_name.as_str() {
            "delegate_subagent" => Some(Box::pin(
                self.exec_delegate_subagent(session_id, &call.arguments),
            )),
            "subagent_status" => Some(Box::pin(
                self.exec_subagent_status(session_id, &call.arguments),
            )),
            "wait_subagent" => Some(Box::pin(
                self.exec_wait_subagent(session_id, &call.arguments),
            )),
            "review_subagent_diff" => Some(Box::pin(
                self.exec_review_subagent_diff(session_id, &call.arguments),
            )),
            "axon_mission" => Some(Box::pin(
                self.exec_axon_mission(session_id, &call.arguments),
            )),
            "axon_mission_watch" => Some(Box::pin(
                self.exec_axon_mission_watch(session_id, &call.arguments),
            )),
            _ => None,
        }
    }

    async fn exec_delegate_subagent(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        // Hard anti-recursion gate: subagents may never spawn nested subagents.
        if self.subagent_depth >= MAX_SUBAGENT_DEPTH {
            return Ok(tool_err(format!(
                "recursive subagent delegation forbidden (max_depth={MAX_SUBAGENT_DEPTH})"
            )));
        }
        let prompt = args
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if prompt.is_empty() {
            return Ok(tool_err("delegate_subagent requires non-empty 'prompt'"));
        }
        let role = args
            .get("role")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("readonly");
        if role != "readonly" && role != "writer" {
            return Ok(tool_err(format!(
                "invalid role '{role}'; expected 'readonly' or 'writer'"
            )));
        }
        let max_cost_tier = args
            .get("max_cost_tier")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("free_pool");
        if max_cost_tier != "free_pool" {
            return Ok(tool_err(
                "paid cost tiers are blocked by default; only 'free_pool' is permitted",
            ));
        }
        let owned_files: Vec<String> = args
            .get("owned_files")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if role == "writer" && (owned_files.is_empty() || owned_files.len() > 32) {
            return Ok(tool_err(
                "writer subagent requires 1..=32 non-empty owned_files entries",
            ));
        }
        let opts = match parse_dispatch_options(args, max_cost_tier) {
            Ok(opts) => opts,
            Err(msg) => return Ok(tool_err(msg)),
        };
        let workspace_key = args
            .get("workspace_key")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| Some(self.ops.workspace_root().display().to_string()));
        let async_mode = args
            .get("async_mode")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);

        // Enforce HarnessTax subagent budget guard before selecting remote or local backend.
        // Note: delegate_subagent is an explicit user/model delegation (not silent auto-fanout),
        // while keeping SingleAgentOnly, free_pool pinning, concurrency slots, token/cost caps,
        // and consecutive-failure circuit breaker fully enforced.
        let parallel_task_count = args
            .get("parallel_task_count")
            .and_then(serde_json::Value::as_u64)
            .map_or(2, |n| (n as usize).max(2));
        let proposal = crate::SubagentDispatchProposal {
            parallel_task_count,
            explicit_parallel: true,
            estimated_tokens_per_task: 0,
            estimated_cost_micros_per_task: 0,
            requested_cost_tier: max_cost_tier.to_string(),
            explicit_paid_approval: false,
            available_pool_slots: 1,
            required_slots: 1,
        };
        if let crate::SubagentGateDecision::FallbackSingleAgent {
            reason,
            circuit_open,
        } = self.subagent_guard.write().try_acquire(&proposal)
        {
            let payload = serde_json::json!({
                "ok": false,
                "fallback_single_agent": true,
                "circuit_open": circuit_open,
                "reason": reason,
            });
            return Ok(ToolExecutionOutput {
                ok: false,
                output_preview: serde_json::to_string_pretty(&payload)
                    .unwrap_or_else(|_| payload.to_string()),
                offloaded_handle: None,
                unified_diff: None,
                error: Some(format!("subagent budget guard blocked dispatch: {reason}")),
                duration_ms: 0,
                sandbox_probe: None,
            });
        }

        let require_axon = self.require_axon_engine_for_subagents();
        if self.engine.is_none() && require_axon {
            self.subagent_guard.write().record_failure(
                1,
                0,
                0,
                Some("axon_engine_not_configured".to_string()),
            );
            return Ok(tool_err(
                "delegate_subagent requires an active Axon compute engine (:4771); local in-process fallback is disabled. Start/connect Axon :4771 and retry.",
            ));
        }

        let (effective_prompt, injected_lesson_ids) = if opts.inject_lessons {
            match build_lesson_recall_query(prompt, &owned_files, role)
                .and_then(|query| self.recall_memory(&query).ok())
            {
                Some(hits) => build_enriched_subagent_prompt(
                    prompt,
                    &owned_files,
                    role,
                    &hits,
                    DEFAULT_LESSON_MAX_BYTES,
                ),
                None => (prompt.to_string(), Vec::new()),
            }
        } else {
            (prompt.to_string(), Vec::new())
        };

        // Dual-mode selection: attempt :4771 directly when configured (avoids an extra probe RTT
        // and preserves /mcp-only mock compatibility). When `require_axon` is false, fall back
        // seamlessly to a local in-process subagent if :4771 is disabled, offline, or rejects dispatch.
        if self.engine.is_some() {
            let (isolation, keep_worktree) = if role == "writer" {
                (Some("worktree".to_string()), Some(true))
            } else {
                (None, None)
            };
            let params = AxonDispatchParams {
                prompt: effective_prompt.clone(),
                role: role.to_string(),
                max_cost_tier: max_cost_tier.to_string(),
                workspace_key,
                owned_files: owned_files.clone(),
                async_mode,
                isolation,
                keep_worktree,
                race: opts.race,
                hedge_after_ms: opts.hedge_after_ms,
                context_symbols: opts.context_symbols.clone(),
                verify_command: opts.verify_command.clone(),
                exclude_slots: Vec::new(),
                slot_id: None,
            };
            match self.dispatch_to_engine(session_id, params).await {
                Ok(mut val) => {
                    let job_id = val
                        .get("jobId")
                        .or_else(|| val.get("job_id"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    let wt_path = val
                        .get("worktree")
                        .and_then(|w| w.get("path"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    let status = val
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(if async_mode { "running" } else { "completed" })
                        .to_string();
                    let is_terminal = matches!(
                        status.as_str(),
                        "completed" | "failed" | "cancelled" | "timed_out"
                    );
                    if is_terminal {
                        if status == "completed" {
                            self.subagent_guard.write().record_success(1, 0, 0);
                        } else {
                            self.subagent_guard.write().record_failure(
                                1,
                                0,
                                0,
                                Some(status.clone()),
                            );
                        }
                    }
                    let tracked = TrackedSubagentJob {
                        job_id: job_id.clone(),
                        parent_session_id: session_id.to_string(),
                        mode: SubagentExecutionMode::AxonEngine,
                        role: role.to_string(),
                        status: status.clone(),
                        prompt_preview: prompt.chars().take(160).collect(),
                        owned_files,
                        worktree_path: wt_path,
                        branch: None,
                        output_text: None,
                        error: None,
                        total_tokens: 0,
                        created_at_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_millis() as u64),
                        finished_at_ms: is_terminal.then(|| {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_millis() as u64)
                        }),
                        stop_hook_fired: false,
                    };
                    self.subagent_jobs.write().insert(job_id.clone(), tracked);
                    if is_terminal {
                        self.fire_subagent_stop_if_needed(session_id, &job_id);
                    }
                    if let Some(obj) = val.as_object_mut() {
                        obj.entry("mode".to_string())
                            .or_insert_with(|| serde_json::json!("axon_engine"));
                        obj.entry("job_id".to_string())
                            .or_insert_with(|| serde_json::json!(job_id));
                        attach_dispatch_audit(obj, &opts, &injected_lesson_ids);
                    }
                    return Ok(ToolExecutionOutput {
                        ok: true,
                        output_preview: serde_json::to_string_pretty(&val)
                            .unwrap_or_else(|_| val.to_string()),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: None,
                        duration_ms: 0,
                        sandbox_probe: None,
                    });
                }
                Err(err) => {
                    if require_axon {
                        self.subagent_guard
                            .write()
                            .record_failure(1, 0, 0, Some(err.to_string()));
                        return Ok(tool_err(format!(
                            "delegate_subagent failed on Axon compute engine (:4771); local in-process fallback is disabled: {err}"
                        )));
                    }
                    // Fall through cleanly to local in-process subagent (slot stays acquired).
                }
            }
        }

        // Seamless standalone/offline fallback: Soma native in-process subagent.
        match self
            .spawn_local_subagent(
                session_id,
                effective_prompt,
                role.to_string(),
                owned_files,
                async_mode,
            )
            .await
        {
            Ok(job) => {
                let ok = !matches!(job.status.as_str(), "failed" | "cancelled");
                let err = job.error.clone();
                let mut payload = serde_json::to_value(&job).unwrap_or(serde_json::Value::Null);
                if let Some(obj) = payload.as_object_mut() {
                    attach_dispatch_audit(obj, &opts, &injected_lesson_ids);
                }
                Ok(ToolExecutionOutput {
                    ok,
                    output_preview: serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| payload.to_string()),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: err,
                    duration_ms: 0,
                    sandbox_probe: None,
                })
            }
            Err(err) => {
                self.subagent_guard
                    .write()
                    .record_failure(1, 0, 0, Some(err.to_string()));
                Ok(ToolExecutionOutput {
                    ok: false,
                    output_preview: String::new(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: Some(err.to_string()),
                    duration_ms: 0,
                    sandbox_probe: None,
                })
            }
        }
    }
}
