use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use axon_budget::{
    CalibrationInvalidationReason, CallUsagePurpose, CallUsageRecord, usd_to_micros,
};
use axon_client_context::ContextAssemblyRequest;
use axon_gateway::{
    CancelToken, GatewayError, ModelTier, ModelTierRouter, OpenAiStreamDelta, RetryPolicy,
    TierConfig,
};
use axon_memory::{MemoryQuery, TrajectoryEventKind, TrajectoryOutcomeEvent};
use axon_observability::{TraceEventKind, TraceLevel, TraceSink};
use axon_protocol::{
    AttributedFragment, CanonicalSegment, ConfirmedWatermark, GatewayRequest, ProtocolVersion,
    SegmentKind, ToolAccessMode, ToolCallMeta, ToolCallRequest, TrustTier,
};
use axon_session::RolloutEvent;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::approvals::PreparedToolCall;
use super::session_ops::{require_non_empty, validate_session_id};
use super::tools::{BridgeOpsView, execute_tool_call_blocking_with_hooks, is_session_builtin_tool};
use super::turn_fallback::{
    FallbackBlockedInfo, FallbackTriggerInfo, filter_non_escalating_fallback_targets,
    is_free_or_local_model, is_pre_delta_fallback_eligible,
};
use super::verify_gate::VerifyGateTracker;
use super::{
    ActiveCancelGuard, DoomLoopGuard, MAX_AGENTS_MD_BYTES, MAX_CONCURRENT_READONLY_TOOLS,
    RoundCallRecord, SessionBridge, build_denied_tool_exec, build_harness_system_prompt_for_mode,
    exec_output_error_sig, scan_large_workspace_skeleton, scan_small_workspace_snapshot,
    tool_args_sha256,
};
use crate::{
    BridgeEvent, GatewayApiFormat, HookEventV1, MAX_ALLOWED_AUTO_TOOL_ROUNDS, PermissionMode,
    PlanSessionState, SomaError, SubmitTurnRequest, TurnOutcome,
};

fn is_malformed_tool_args_error(err: &GatewayError) -> bool {
    matches!(
        err,
        GatewayError::Decode(msg)
            if msg.contains("malformed tool call arguments")
                || msg.contains("malformed Anthropic tool_use input")
    )
}

impl SessionBridge {
    /// Configures prefill silence heartbeat timing (used by tests and tuning).
    pub fn set_prefill_heartbeat_timing(&self, threshold_ms: u64, interval_ms: u64) {
        *self.prefill_heartbeat_threshold_ms.write() = threshold_ms.max(10);
        *self.prefill_heartbeat_interval_ms.write() = interval_ms.max(10);
    }

    /// Sets the default maximum automatic tool rounds per turn (clamped to `1..=MAX_ALLOWED_AUTO_TOOL_ROUNDS`).
    pub fn set_max_auto_tool_rounds(&self, rounds: usize) {
        *self.max_auto_tool_rounds.write() = rounds.clamp(1, MAX_ALLOWED_AUTO_TOOL_ROUNDS);
    }

    /// Returns the configured default maximum automatic tool rounds per turn.
    #[must_use]
    pub fn max_auto_tool_rounds(&self) -> usize {
        *self.max_auto_tool_rounds.read()
    }

    /// Requests cooperative cancellation of an in-flight turn for `session_id`.
    pub fn cancel_turn(&self, session_id: &str) -> Result<bool, SomaError> {
        validate_session_id(session_id)?;
        if let Some(tok) = self.active_cancels.read().get(session_id) {
            tok.cancel();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(super) fn register_active_cancel(
        &self,
        session_id: &str,
        token: CancelToken,
    ) -> ActiveCancelGuard<'_> {
        self.active_cancels
            .write()
            .insert(session_id.to_string(), token);
        ActiveCancelGuard {
            bridge: self,
            session_id: session_id.to_string(),
        }
    }

    /// Runs L3 context assembly and optionally executes a bounded multi-turn tool loop without holding locks across `.await`.
    pub async fn submit_turn(
        &self,
        session_id: &str,
        req: SubmitTurnRequest,
    ) -> Result<TurnOutcome, SomaError> {
        self.submit_turn_with_deadline(session_id, req, None).await
    }

    /// Runs L3 context assembly and a bounded multi-turn tool loop with an optional enclosing turn
    /// deadline used to dynamically clamp `run_command` timeouts.
    pub async fn submit_turn_with_deadline(
        &self,
        session_id: &str,
        req: SubmitTurnRequest,
        turn_deadline: Option<Instant>,
    ) -> Result<TurnOutcome, SomaError> {
        self.submit_turn_with_cancel(session_id, req, CancelToken::new(), turn_deadline)
            .await
    }

    /// Runs L3 context assembly and a bounded multi-turn tool loop with a caller-supplied
    /// cancellation token and an optional enclosing turn deadline.
    pub async fn submit_turn_with_cancel(
        &self,
        session_id: &str,
        req: SubmitTurnRequest,
        cancel: CancelToken,
        turn_deadline: Option<Instant>,
    ) -> Result<TurnOutcome, SomaError> {
        validate_session_id(session_id)?;
        require_non_empty("content", &req.content)?;
        if cancel.is_cancelled() {
            return Err(SomaError::Gateway(GatewayError::Cancelled));
        }

        let _cancel_guard = self.register_active_cancel(session_id, cancel.clone());
        let max_rounds = req
            .max_tool_rounds
            .unwrap_or_else(|| self.max_auto_tool_rounds())
            .clamp(1, MAX_ALLOWED_AUTO_TOOL_ROUNDS);

        if !req.dry_run {
            let prompt_hook = self.run_session_hooks(
                session_id,
                HookEventV1::UserPromptSubmit,
                None,
                serde_json::json!({
                    "event": "user_prompt_submit",
                    "session_id": session_id,
                    "content": req.content,
                }),
            );
            if let crate::HookDecision::Deny { reason } = prompt_hook.decision {
                return Err(SomaError::InvalidRequest(format!(
                    "blocked by user_prompt_submit hook: {reason}"
                )));
            }
        }

        let user_prompt = req.content.clone();
        let (outcome, tool_calls) = self
            .execute_llm_round(
                session_id,
                Some(req.content),
                req.attachment_ids.clone(),
                0,
                req.requested_tool_names.clone(),
                req.memory_query.clone(),
                req.dry_run,
                req.stream,
                req.timestamp_ms,
                Some(&cancel),
            )
            .await?;

        let final_outcome = if req.dry_run || tool_calls.is_empty() {
            outcome
        } else {
            self.run_auto_tool_loop(
                session_id,
                outcome,
                tool_calls,
                &user_prompt,
                &req.requested_tool_names,
                req.stream,
                req.timestamp_ms,
                max_rounds,
                &cancel,
                turn_deadline,
            )
            .await?
        };
        if !req.dry_run {
            let _ = self.run_session_hooks(
                session_id,
                HookEventV1::Stop,
                None,
                serde_json::json!({
                    "event": "stop",
                    "session_id": session_id,
                    "turn_index": final_outcome.turn_index,
                    "compacted": final_outcome.compacted,
                }),
            );
        }
        Ok(final_outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_auto_tool_loop(
        &self,
        session_id: &str,
        mut outcome: TurnOutcome,
        mut tool_calls: Vec<ToolCallRequest>,
        user_prompt: &str,
        requested_tool_names: &[String],
        stream: bool,
        timestamp_ms: u64,
        max_rounds: usize,
        cancel: &CancelToken,
        turn_deadline: Option<Instant>,
    ) -> Result<TurnOutcome, SomaError> {
        let mut round = 0usize;
        let mut doom_guard = DoomLoopGuard::default();
        let ws_root_for_gate = self.ops.workspace_root();
        let mut verify_gate = VerifyGateTracker::new(&ws_root_for_gate);
        let mut consecutive_tool_failures = 0usize;
        let mut reflected_this_streak = false;

        while !tool_calls.is_empty() && round < max_rounds {
            if cancel.is_cancelled() {
                self.emit(BridgeEvent::TurnCancelled {
                    session_id: session_id.to_string(),
                    turn_index: outcome.turn_index,
                    reason: "turn cancelled by user".to_string(),
                });
                return Ok(outcome);
            }

            enum PreparedRoundItem {
                Execute {
                    call: ToolCallRequest,
                    wrapper: Option<String>,
                    auto_root: Option<std::path::PathBuf>,
                },
                Denied {
                    call: ToolCallRequest,
                    reason: String,
                },
            }

            let mut any_pending_approval = false;
            let mut round_items: Vec<PreparedRoundItem> = Vec::new();
            for call in tool_calls {
                let orig_call = call.clone();
                match self.prepare_tool_call(
                    session_id,
                    outcome.turn_index,
                    call,
                    true,
                    timestamp_ms,
                ) {
                    Ok(PreparedToolCall::Pending(_)) => {
                        any_pending_approval = true;
                    }
                    Ok(PreparedToolCall::Execute {
                        call,
                        wrapper,
                        auto_root,
                    }) => {
                        round_items.push(PreparedRoundItem::Execute {
                            call,
                            wrapper,
                            auto_root,
                        });
                    }
                    Err(err) => {
                        let reason = match err {
                            SomaError::InvalidRequest(msg) => msg,
                            other => other.to_string(),
                        };
                        round_items.push(PreparedRoundItem::Denied {
                            call: orig_call,
                            reason,
                        });
                    }
                }
            }

            let remaining_after_round = max_rounds.saturating_sub(round + 1);
            let round_budget_hint = if !any_pending_approval {
                doom_guard.round_hint(max_rounds, remaining_after_round)
            } else {
                None
            };

            let mut round_records: Vec<RoundCallRecord> = Vec::new();
            let mut idx = 0usize;
            while idx < round_items.len() {
                if cancel.is_cancelled() {
                    self.emit(BridgeEvent::TurnCancelled {
                        session_id: session_id.to_string(),
                        turn_index: outcome.turn_index,
                        reason: "turn cancelled by user".to_string(),
                    });
                    return Ok(outcome);
                }

                let is_batchable_readonly = matches!(
                    &round_items[idx],
                    PreparedRoundItem::Execute { call, auto_root: None, .. }
                        if call.access_mode == ToolAccessMode::ReadOnly
                            && !is_session_builtin_tool(&call.tool_name)
                );

                if is_batchable_readonly {
                    let start = idx;
                    let mut batch: Vec<(ToolCallRequest, Option<String>)> = Vec::new();
                    while idx < round_items.len() {
                        if let PreparedRoundItem::Execute {
                            call,
                            wrapper,
                            auto_root: None,
                        } = &round_items[idx]
                            && call.access_mode == ToolAccessMode::ReadOnly
                            && !is_session_builtin_tool(&call.tool_name)
                        {
                            batch.push((call.clone(), wrapper.clone()));
                            idx += 1;
                        } else {
                            break;
                        }
                    }
                    if batch.len() == 1 {
                        let (call, wrapper) = &batch[0];
                        let args_hash = tool_args_sha256(&call.arguments);
                        let is_last_in_round = start + 1 == round_items.len();
                        let hint = is_last_in_round
                            .then_some(round_budget_hint.as_deref())
                            .flatten();
                        if let Ok(res) = self
                            .execute_and_record_tool_async_with_wrapper(
                                session_id,
                                outcome.turn_index,
                                call.clone(),
                                wrapper.as_deref(),
                                None,
                                timestamp_ms,
                                Some(cancel),
                                turn_deadline,
                                hint,
                            )
                            .await
                        {
                            round_records.push(RoundCallRecord::from_invoke(call, args_hash, &res));
                        }
                    } else {
                        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_READONLY_TOOLS));
                        let mut join_set = JoinSet::new();
                        for (offset, (call, wrapper)) in batch.iter().cloned().enumerate() {
                            let permit_sem = Arc::clone(&sem);
                            let ops = Arc::clone(&self.ops);
                            let mcp = Arc::clone(&self.mcp);
                            let cancel_tok = cancel.clone();
                            let events_tx = self.events.clone();
                            let sess_id = session_id.to_string();
                            join_set.spawn(async move {
                                let _permit = permit_sem.acquire_owned().await.map_err(|err| {
                                    SomaError::Io(format!("semaphore closed: {err}"))
                                })?;
                                let call_for_blocking = call.clone();
                                let budget = crate::inline_budget_for_call(&call);
                                let res = tokio::task::spawn_blocking(move || {
                                    execute_tool_call_blocking_with_hooks(
                                        ops.as_ref(),
                                        mcp.as_ref(),
                                        &call_for_blocking,
                                        None,
                                        budget,
                                        Some(&cancel_tok),
                                        Some(&events_tx),
                                        Some(&sess_id),
                                        turn_deadline,
                                    )
                                })
                                .await
                                .map_err(|err| {
                                    SomaError::Io(format!("tool execution join failed: {err}"))
                                })?;
                                Ok::<_, SomaError>((offset, call, wrapper, res))
                            });
                        }

                        let mut completed = Vec::with_capacity(batch.len());
                        while let Some(joined) = join_set.join_next().await {
                            match joined {
                                Ok(Ok(item)) => completed.push(item),
                                Ok(Err(err)) => return Err(err),
                                Err(err) => {
                                    return Err(SomaError::Io(format!(
                                        "concurrent tool task join failed: {err}"
                                    )));
                                }
                            }
                        }
                        completed.sort_by_key(|(offset, _, _, _)| *offset);

                        for (offset, call, wrapper, exec_res) in completed {
                            if let Ok((exec, degraded)) = exec_res {
                                if let Some((ext_id, diag)) = degraded {
                                    self.handle_mcp_degraded(&ext_id, diag);
                                }
                                let ok = exec.ok;
                                let sig = exec_output_error_sig(&exec);
                                let args_hash = tool_args_sha256(&call.arguments);
                                let is_last_in_round = start + offset + 1 == round_items.len();
                                let hint = is_last_in_round
                                    .then_some(round_budget_hint.as_deref())
                                    .flatten();
                                let _ = self.record_tool_execution_with_wrapper(
                                    session_id,
                                    outcome.turn_index,
                                    &call,
                                    wrapper.as_deref(),
                                    exec,
                                    timestamp_ms,
                                    hint,
                                )?;
                                round_records
                                    .push(RoundCallRecord::from_call(&call, args_hash, ok, sig));
                            }
                        }
                    }
                } else {
                    match &round_items[idx] {
                        PreparedRoundItem::Execute {
                            call,
                            wrapper,
                            auto_root,
                        } => {
                            let call = call.clone();
                            let wrapper = wrapper.clone();
                            idx += 1;
                            let args_hash = tool_args_sha256(&call.arguments);
                            let is_last_in_round = idx == round_items.len();
                            let hint = is_last_in_round
                                .then_some(round_budget_hint.as_deref())
                                .flatten();
                            if let Ok(res) = self
                                .execute_and_record_tool_async_with_wrapper(
                                    session_id,
                                    outcome.turn_index,
                                    call.clone(),
                                    wrapper.as_deref(),
                                    auto_root.clone(),
                                    timestamp_ms,
                                    Some(cancel),
                                    turn_deadline,
                                    hint,
                                )
                                .await
                            {
                                round_records
                                    .push(RoundCallRecord::from_invoke(&call, args_hash, &res));
                            }
                        }
                        PreparedRoundItem::Denied { call, reason } => {
                            let call = call.clone();
                            let reason = reason.clone();
                            idx += 1;
                            let args_hash = tool_args_sha256(&call.arguments);
                            let is_last_in_round = idx == round_items.len();
                            let hint = is_last_in_round
                                .then_some(round_budget_hint.as_deref())
                                .flatten();
                            let eff_mode = self
                                .effective_tool_loading_mode_for_session(session_id)
                                .unwrap_or(crate::ToolLoadingMode::Progressive);
                            let (exec, sig) = build_denied_tool_exec(reason, eff_mode);
                            let _ = self.record_tool_execution_with_wrapper(
                                session_id,
                                outcome.turn_index,
                                &call,
                                None,
                                exec,
                                timestamp_ms,
                                hint,
                            )?;
                            round_records
                                .push(RoundCallRecord::from_call(&call, args_hash, false, sig));
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                self.emit(BridgeEvent::TurnCancelled {
                    session_id: session_id.to_string(),
                    turn_index: outcome.turn_index,
                    reason: "turn cancelled by user".to_string(),
                });
                return Ok(outcome);
            }

            if round_records.iter().any(|r| !r.ok) {
                consecutive_tool_failures += 1;
                if consecutive_tool_failures >= 2 && !reflected_this_streak {
                    reflected_this_streak = true;
                    let prev_count = self.evolver.read().candidates().len();
                    if let Ok(report) = self.finalize_session_reflection(session_id, timestamp_ms) {
                        let new_candidates = report.candidates.len().saturating_sub(prev_count);
                        self.emit(BridgeEvent::ReflectionCompleted {
                            session_id: session_id.to_string(),
                            candidate_count: report.candidates.len(),
                            new_candidates,
                        });
                        if !report.candidates.is_empty() {
                            self.emit_notification(
                                session_id,
                                "reflection_completed",
                                &format!(
                                    "Auto-reflection distilled {} candidate lesson(s)",
                                    report.candidates.len()
                                ),
                            );
                        }
                    }
                }
            } else if !round_records.is_empty() {
                consecutive_tool_failures = 0;
                reflected_this_streak = false;
            }

            verify_gate.observe_round(&round_records);
            if let Some(doom_reason) = doom_guard.record_round(&round_records) {
                if let Some(active) = self.sessions.write().get_mut(session_id) {
                    active.trajectory_events.push(TrajectoryOutcomeEvent {
                        event_id: format!(
                            "doom-loop:{session_id}:t{}:r{round}",
                            outcome.turn_index
                        ),
                        session_id: session_id.to_string(),
                        turn_index: outcome.turn_index,
                        timestamp_ms,
                        kind: TrajectoryEventKind::RetryExhausted,
                        tool_name: round_records.last().map(|r| r.tool_name.clone()),
                        error_code: "doom_loop".to_string(),
                        error_signature: doom_reason.clone(),
                        resolution_hint: Some(
                            "inspect tool error output and adjust arguments before retrying"
                                .to_string(),
                        ),
                        source_trust_tier: TrustTier::Tool,
                        evidence_ref: format!(
                            "session:{session_id}/turn:{}/round:{round}",
                            outcome.turn_index
                        ),
                        tags: vec!["doom_loop".to_string(), "retry_exhausted".to_string()],
                    });
                }
                let prev_count = self.evolver.read().candidates().len();
                if let Ok(report) = self.finalize_session_reflection(session_id, timestamp_ms) {
                    let new_candidates = report.candidates.len().saturating_sub(prev_count);
                    self.emit(BridgeEvent::ReflectionCompleted {
                        session_id: session_id.to_string(),
                        candidate_count: report.candidates.len(),
                        new_candidates,
                    });
                }
                self.emit_notification(session_id, "doom_loop", &doom_reason);
                self.emit(BridgeEvent::TurnFailed {
                    session_id: session_id.to_string(),
                    turn_index: outcome.turn_index,
                    error: doom_reason,
                });
                break;
            }

            let pause_for_user = {
                let sessions = self.sessions.read();
                sessions.get(session_id).is_some_and(|active| {
                    active.pending_question.is_some()
                        || matches!(active.plan_state, PlanSessionState::AwaitingApproval { .. })
                })
            };
            if any_pending_approval || pause_for_user {
                break;
            }

            round += 1;
            let (next_outcome, next_calls) = self
                .execute_llm_round(
                    session_id,
                    None,
                    Vec::new(),
                    round as u64,
                    requested_tool_names.to_vec(),
                    None,
                    false,
                    stream,
                    timestamp_ms,
                    Some(cancel),
                )
                .await?;
            outcome = next_outcome;
            tool_calls = next_calls;
            if tool_calls.is_empty()
                && !verify_gate.has_fired()
                && verify_gate.had_any_mutation()
                && round < max_rounds
            {
                let gate_eligible = {
                    let sessions = self.sessions.read();
                    sessions.get(session_id).is_some_and(|active| {
                        active.permission_mode != PermissionMode::PlanOnly
                            && active.pending_question.is_none()
                            && !matches!(
                                active.plan_state,
                                PlanSessionState::AwaitingApproval { .. }
                            )
                    })
                };
                if gate_eligible
                    && let Some(gate_prompt) = verify_gate.check_before_conclude(
                        &ws_root_for_gate,
                        user_prompt,
                        max_rounds,
                    )
                {
                    round += 1;
                    let (gate_outcome, gate_calls) = self
                        .execute_llm_round(
                            session_id,
                            Some(gate_prompt),
                            Vec::new(),
                            round as u64,
                            requested_tool_names.to_vec(),
                            None,
                            false,
                            stream,
                            timestamp_ms,
                            Some(cancel),
                        )
                        .await?;
                    outcome = gate_outcome;
                    tool_calls = gate_calls;
                }
            }
        }

        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_llm_round(
        &self,
        session_id: &str,
        user_content: Option<String>,
        attachment_ids: Vec<String>,
        round_index: u64,
        requested_tool_names: Vec<String>,
        memory_query: Option<MemoryQuery>,
        dry_run: bool,
        stream: bool,
        timestamp_ms: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<(TurnOutcome, Vec<ToolCallRequest>), SomaError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(SomaError::Gateway(GatewayError::Cancelled));
        }
        let active_gateway = if dry_run {
            None
        } else {
            self.gateway.read().clone()
        };
        let active_router = if dry_run {
            None
        } else {
            self.tier_router.read().clone()
        };
        if !dry_run && active_gateway.is_none() && active_router.is_none() {
            return Err(SomaError::InvalidRequest(
                "gateway is not configured; pass dry_run=true or configure /v1/gateway".to_string(),
            ));
        }

        let (_, _) = self.ensure_loaded(session_id)?;
        let (selected_tier, cost_limit_reached) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let is_planning = active.permission_mode == PermissionMode::PlanOnly
                || matches!(active.plan_state, PlanSessionState::Drafting { .. });
            let tier = if is_planning {
                ModelTier::Planner
            } else {
                active.model_tier
            };
            (tier, active.budget.is_hard_cost_limit_reached())
        };
        let router_has_selected = active_router
            .as_ref()
            .is_some_and(|router| router.tier_config(selected_tier).is_some());
        let router_has_fallback = active_router
            .as_ref()
            .is_some_and(|router| router.tier_config(ModelTier::Fallback).is_some());
        let use_router = router_has_selected || (active_gateway.is_none() && router_has_fallback);
        if !dry_run && !use_router && active_gateway.is_none() {
            return Err(SomaError::InvalidRequest(
                "no configured gateway or matching routing tier available".to_string(),
            ));
        }
        if !dry_run && cost_limit_reached {
            let msg = "hard cost USD limit reached; refusing further model calls".to_string();
            let turn_idx = self
                .sessions
                .read()
                .get(session_id)
                .map_or(1, |a| a.turn_count().max(1));
            self.emit(BridgeEvent::TurnFailed {
                session_id: session_id.to_string(),
                turn_index: turn_idx,
                error: msg.clone(),
            });
            return Err(SomaError::Budget(msg));
        }
        let ext_fragments = self.extensions.read().active_skill_fragments();
        let ws_root = self.ops.workspace_root();
        let global_dir = crate::config::default_user_config_path()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let instructions_report = crate::skills_discovery::discover_workspace_instructions(
            &ws_root,
            global_dir.as_deref(),
            MAX_AGENTS_MD_BYTES,
        );
        let workspace_agents_md = (!instructions_report.combined_prompt.trim().is_empty())
            .then_some(instructions_report.combined_prompt);
        let discovered_skills =
            crate::skills_discovery::discover_skills(&ws_root, global_dir.as_deref());
        let skills_catalog_prompt =
            crate::skills_discovery::render_skills_catalog_prompt(&discovered_skills);
        let user_inline_attachments = self.resolve_inline_image_attachments(&attachment_ids);
        let has_explicit_memory_query = memory_query.is_some();
        let (
            turn_index,
            mut assembly,
            gw_req_model,
            stage_fold_notice,
            pending_hook_ctxs,
            auto_recall_query,
            session_model_tier,
            session_perm_mode,
        ) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let snap = active.ledger.snapshot().clone();
            let prev_wm_turn = snap
                .confirmed_watermark
                .as_ref()
                .map_or(0, |w| w.turn_index);
            let turn_index = active.turn_count().max(prev_wm_turn) + 1;
            let tier = active.model_tier;
            let perm_mode = active.permission_mode;
            let base_model = active_gateway
                .as_ref()
                .map(|gw| {
                    if snap.model_id == "axon-default" || snap.model_id == "unconfigured" {
                        gw.client.config().default_model.clone()
                    } else {
                        snap.model_id.clone()
                    }
                })
                .unwrap_or_else(|| snap.model_id.clone());
            let model_for_gw = self.resolve_effective_model_for_tier(selected_tier, &base_model);

            // Build auto-recall query from user input + recent tool error signatures (no lock held later).
            let auto_recall_query = if !has_explicit_memory_query {
                let mut parts = Vec::new();
                if let Some(ref uc) = user_content {
                    parts.push(uc.trim().to_string());
                }
                for ev in active.trajectory_events.iter().rev().take(2) {
                    if !ev.error_signature.trim().is_empty() {
                        parts.push(ev.error_signature.trim().to_string());
                    }
                }
                let joined = parts.join(" ");
                (!joined.trim().is_empty()).then_some(joined)
            } else {
                None
            };
            let pending_hook_ctxs = std::mem::take(&mut active.pending_hook_contexts);
            if user_content.is_some() {
                active.consecutive_tool_failures_by_name.clear();
            }

            let effective_tool_mode = self.resolve_effective_tool_loading_mode(active, &ws_root);
            let ws_snapshot = active
                .initial_workspace_files_snapshot
                .get_or_insert_with(|| scan_small_workspace_snapshot(&ws_root))
                .clone();
            let ws_skeleton = active
                .initial_workspace_skeleton
                .get_or_insert_with(|| {
                    if ws_snapshot.is_none() {
                        scan_large_workspace_skeleton(&ws_root)
                    } else {
                        None
                    }
                })
                .clone();
            let prompt_model_id = active
                .frozen_prompt_model_id
                .get_or_insert_with(|| {
                    let candidate = [base_model.as_str(), model_for_gw.as_str()]
                        .into_iter()
                        .map(str::trim)
                        .find(|m| !m.is_empty() && *m != "axon-default" && *m != "unconfigured");
                    candidate.map(ToString::to_string)
                })
                .clone();
            let mut seen_ids = HashSet::new();
            let mut fragments = Vec::new();
            let mut push_unique = |frag: AttributedFragment| {
                if seen_ids.insert(frag.id.clone()) {
                    fragments.push(frag);
                }
            };
            push_unique(AttributedFragment {
                id: "harness-system".to_string(),
                kind: SegmentKind::System,
                trust_tier: TrustTier::User,
                source: "builtin:harness".to_string(),
                content: build_harness_system_prompt_for_mode(
                    &ws_root,
                    ws_snapshot.as_deref(),
                    ws_skeleton.as_deref(),
                    effective_tool_mode,
                    prompt_model_id.as_deref(),
                ),
                token_estimate: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool_name: None,
                attachments: Vec::new(),
            });
            if let Some(agents_md) = workspace_agents_md {
                push_unique(AttributedFragment {
                    id: "workspace-agents-md".to_string(),
                    kind: SegmentKind::Developer,
                    trust_tier: TrustTier::User,
                    source: "workspace:AGENTS.md".to_string(),
                    content: agents_md,
                    token_estimate: None,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    tool_name: None,
                    attachments: Vec::new(),
                });
            }
            if !skills_catalog_prompt.trim().is_empty() {
                push_unique(AttributedFragment {
                    id: "workspace-skills-catalog".to_string(),
                    kind: SegmentKind::Developer,
                    trust_tier: TrustTier::User,
                    source: "workspace:skills".to_string(),
                    content: skills_catalog_prompt,
                    token_estimate: None,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    tool_name: None,
                    attachments: Vec::new(),
                });
            }
            for frag in ext_fragments {
                push_unique(frag);
            }
            for frag in active.history_fragments() {
                push_unique(frag);
            }
            if let Some(ref content) = user_content {
                push_unique(AttributedFragment {
                    id: format!("user-t{turn_index}"),
                    kind: SegmentKind::UserMessage,
                    trust_tier: TrustTier::User,
                    source: "user".to_string(),
                    content: content.clone(),
                    token_estimate: None,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    tool_name: None,
                    attachments: user_inline_attachments.clone(),
                });
            }
            let requested_tools = if !dry_run
                && requested_tool_names.is_empty()
                && (use_router
                    || active_gateway.as_ref().is_some_and(|gw| {
                        matches!(
                            gw.api_format,
                            GatewayApiFormat::OpenaiCompat
                                | GatewayApiFormat::AnthropicMessages
                                | GatewayApiFormat::OpenaiResponses
                                | GatewayApiFormat::GeminiNative
                        )
                    })) {
                self.resolve_tool_names_for_effective_mode(
                    effective_tool_mode,
                    &active.activated_tools,
                )
            } else {
                requested_tool_names
            };
            if active.last_model_id != model_for_gw {
                active
                    .calibrator
                    .invalidate(CalibrationInvalidationReason::ModelSwitched);
                active.last_model_id = model_for_gw.clone();
            }
            let mut assemble_req = ContextAssemblyRequest {
                session_id: snap.session_id.clone(),
                session_mode: snap.mode,
                model_id: model_for_gw.clone(),
                provider_id: snap.provider_id.clone(),
                turn_index,
                fragments,
                attachments: Vec::new(),
                requested_tool_names: requested_tools,
                result_handles: Vec::new(),
                memory_query,
                confirmed_watermark: snap.confirmed_watermark.clone(),
                capabilities: None,
                previous_plan_id: active.last_plan_id,
                prefix_calibration: active.calibrator.active_calibration().cloned(),
                calibration_generation: active.calibrator.generation(),
                window_budget: Some(active.calibrator.window().clone()),
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            };
            let ops_view = BridgeOpsView {
                workspace: self.ops.as_ref(),
                mcp: self.mcp.as_ref(),
            };
            let memory_guard = self.memory.read();
            let attachments_guard = self.attachments.read();
            let mut snap_for_cut = snap.clone();
            let mut outcome = match self.orchestrator.assemble(
                &assemble_req,
                &*attachments_guard,
                &ops_view,
                Some(&*memory_guard),
                Some(&active.budget),
            ) {
                Ok(out) => out,
                Err(err)
                    if assemble_req.confirmed_watermark.is_some() && {
                        let msg = err.to_string().to_ascii_lowercase();
                        matches!(err, axon_client_context::ContextError::LiveCut(_))
                            || msg.contains("watermark")
                            || msg.contains("prefix")
                    } =>
                {
                    assemble_req.confirmed_watermark = None;
                    snap_for_cut.confirmed_watermark = None;
                    self.orchestrator
                        .assemble(
                            &assemble_req,
                            &*attachments_guard,
                            &ops_view,
                            Some(&*memory_guard),
                            Some(&active.budget),
                        )
                        .map_err(|retry_err| SomaError::Context(retry_err.to_string()))?
                }
                Err(err) => return Err(SomaError::Context(err.to_string())),
            };
            drop(attachments_guard);
            drop(memory_guard);

            let stage_fold_notice = Self::apply_live_cut_and_hard_cap(
                active,
                &snap_for_cut,
                &model_for_gw,
                turn_index,
                user_content.is_some(),
                &mut outcome,
                timestamp_ms,
            )?;
            active.last_plan_id = Some(outcome.plan.plan_id);
            (
                turn_index,
                outcome,
                model_for_gw,
                stage_fold_notice,
                pending_hook_ctxs,
                auto_recall_query,
                tier,
                perm_mode,
            )
        };

        // Append auto-recalled verified memories strictly to dynamic_suffix_segments with
        // SegmentKind::MemoryRecall + TrustTier::Tool + cacheable=false so stable_prefix_segments
        // and prefix_sha256 NEVER drift (zero KV-Cache jitter, zero TrustTier::User elevation).
        if let Some(ref query_text) = auto_recall_query {
            let hits = self.auto_recall_verified_memories(query_text);
            for hit in hits {
                let seg_id = format!("auto-mem-{}", hit.entry.entry_id);
                if !assembly
                    .plan
                    .dynamic_suffix_segments
                    .iter()
                    .any(|s| s.segment_id == seg_id)
                {
                    assembly
                        .plan
                        .dynamic_suffix_segments
                        .push(CanonicalSegment::new(
                            seg_id,
                            SegmentKind::MemoryRecall,
                            TrustTier::Tool,
                            false,
                            hit.entry.content,
                            Vec::new(),
                        ));
                }
                if !assembly.recalled_memory_ids.contains(&hit.entry.entry_id) {
                    assembly.recalled_memory_ids.push(hit.entry.entry_id);
                }
            }
        }

        // Inject hooks.v2 additional_context strictly into dynamic_suffix_segments as Tool tier.
        for (idx, (ext_id, ctx)) in pending_hook_ctxs.into_iter().enumerate() {
            assembly
                .plan
                .dynamic_suffix_segments
                .push(CanonicalSegment::new(
                    format!("hook-ctx-{ext_id}-t{turn_index}-{idx}"),
                    SegmentKind::ToolOutput,
                    TrustTier::Tool,
                    false,
                    ctx,
                    Vec::new(),
                ));
        }

        self.emit(BridgeEvent::PromptPlanned {
            session_id: session_id.to_string(),
            turn_index,
            plan_id: assembly.plan.plan_id,
            prefix_sha256: assembly.plan.prefix_sha256.clone(),
            prefix_bytes: assembly.plan.prefix_bytes,
            compacted: assembly.compaction_report.folded_segment_count > 0,
            folded_segments: assembly.compaction_report.folded_segment_count,
        });

        let compacted = assembly.compaction_report.folded_segment_count > 0;
        if dry_run {
            return Ok((
                TurnOutcome {
                    turn_index,
                    plan: assembly.plan,
                    output_text: None,
                    usage: None,
                    confirmed_watermark: None,
                    compacted,
                    recalled_memory_ids: assembly.recalled_memory_ids,
                },
                Vec::new(),
            ));
        }

        let primary_model_for_trace = gw_req_model.clone();
        let mut gw_req = GatewayRequest {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            model: gw_req_model,
            plan: assembly.plan.clone(),
            stream: stream
                || use_router
                || active_gateway.as_ref().is_some_and(|gw| {
                    matches!(
                        gw.api_format,
                        GatewayApiFormat::OpenaiCompat
                            | GatewayApiFormat::AnthropicMessages
                            | GatewayApiFormat::OpenaiResponses
                            | GatewayApiFormat::GeminiNative
                    )
                }),
            max_output_tokens: None,
            temperature: None,
            reasoning_effort: active_gateway
                .as_ref()
                .and_then(|gw| gw.reasoning_effort.clone())
                .or_else(|| match session_model_tier {
                    axon_gateway::ModelTier::Planner => Some("high".to_string()),
                    axon_gateway::ModelTier::Fast => Some("low".to_string()),
                    _ => None,
                }),
            thinking_budget_tokens: active_gateway
                .as_ref()
                .and_then(|gw| gw.thinking_budget_tokens),
        };
        if let Some(notice) = stage_fold_notice {
            gw_req
                .plan
                .dynamic_suffix_segments
                .push(CanonicalSegment::new(
                    format!("live-compact-notice-t{turn_index}"),
                    SegmentKind::Developer,
                    TrustTier::User,
                    false,
                    notice,
                    Vec::new(),
                ));
        }

        let delta_tx = self.event_publisher();
        let delta_session = session_id.to_string();
        let first_token_seen = Arc::new(AtomicBool::new(false));
        let hb_guard = self.spawn_prefill_heartbeat(
            session_id.to_string(),
            turn_index,
            assembly.effective_input_tokens,
            Arc::clone(&first_token_seen),
        );
        let on_stream_delta = |ev: OpenAiStreamDelta<'_>| {
            first_token_seen.store(true, Ordering::Release);
            match ev {
                OpenAiStreamDelta::Text(chunk) => {
                    let _ = delta_tx.send(BridgeEvent::TurnDelta {
                        session_id: delta_session.clone(),
                        turn_index,
                        delta: chunk.to_string(),
                    });
                }
                OpenAiStreamDelta::Reasoning(chunk) => {
                    let _ = delta_tx.send(BridgeEvent::ReasoningDelta {
                        session_id: delta_session.clone(),
                        turn_index,
                        delta: chunk.to_string(),
                    });
                }
            }
        };
        let pricing_catalog = self.pricing_catalog.read().clone();
        let gw_started = Instant::now();
        let mut fallback_triggered: Option<FallbackTriggerInfo> = None;
        let mut fallback_blocked: Option<FallbackBlockedInfo> = None;
        let mut attempt = 0usize;
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(SomaError::Gateway(GatewayError::Cancelled));
        }
        let ledger_req_id = gw_req.request_id.to_string();
        let ledger_provider = if use_router
            && let Some(target) = active_router
                .as_ref()
                .and_then(|r| r.tier_config(selected_tier))
                .and_then(|tc| tc.targets.first())
        {
            target.gateway.provider_id.clone()
        } else {
            active_gateway
                .as_ref()
                .map(|g| g.client.config().provider_id.clone())
                .unwrap_or_else(|| "routed".to_string())
        };
        self.record_model_dispatch(
            &ledger_req_id,
            session_id,
            &gw_req.model,
            &ledger_provider,
            timestamp_ms,
        );
        let (gw_res, resolved_provider_id, api_format_str, route_receipt) = loop {
            let (gw_res, resolved_provider_id, api_format_str, route_receipt) = if use_router
                && let Some(router) = active_router.as_ref()
            {
                let primary_tier_cfg = router.tier_config(selected_tier);
                let fallback_tier_cfg = (selected_tier != ModelTier::Fallback)
                    .then(|| router.tier_config(ModelTier::Fallback))
                    .flatten();
                let (primary_provider_hint, primary_model_hint, primary_endpoint_hint) =
                    primary_tier_cfg
                        .and_then(|tc| tc.targets.first())
                        .map(|t| {
                            (
                                t.gateway.provider_id.clone(),
                                t.effective_model().to_string(),
                                t.gateway.endpoint_url.clone(),
                            )
                        })
                        .unwrap_or_else(|| {
                            (
                                "routed".to_string(),
                                primary_model_for_trace.clone(),
                                String::new(),
                            )
                        });
                let primary_is_free = is_free_or_local_model(
                    &primary_provider_hint,
                    &primary_model_hint,
                    &primary_endpoint_hint,
                    &pricing_catalog,
                );
                let (eligible_fallback_targets, blocked_paid_count) = fallback_tier_cfg
                    .map(|fc| {
                        filter_non_escalating_fallback_targets(
                            primary_is_free,
                            &fc.targets,
                            &pricing_catalog,
                        )
                    })
                    .unwrap_or_else(|| (Vec::new(), 0));
                let router_to_call = if let Some(pc) = primary_tier_cfg
                    && fallback_tier_cfg.is_some()
                    && blocked_paid_count > 0
                {
                    if eligible_fallback_targets.is_empty() {
                        ModelTierRouter::new(vec![pc.clone()]).ok()
                    } else if let Some(fc) = fallback_tier_cfg {
                        let mut filtered_fc = fc.clone();
                        filtered_fc.targets = eligible_fallback_targets.clone();
                        ModelTierRouter::new(vec![pc.clone(), filtered_fc]).ok()
                    } else {
                        None
                    }
                } else {
                    None
                };
                let active_call_router = router_to_call.as_ref().unwrap_or(router);

                match active_call_router
                    .send_routed_stream(selected_tier, &gw_req, cancel, &on_stream_delta)
                    .await
                {
                    Ok(routed) => {
                        let prov = routed.receipt.provider_id.clone();
                        let fmt_str = format!("{:?}", routed.receipt.protocol);
                        if routed.receipt.resolved_tier == ModelTier::Fallback
                            && routed.receipt.requested_tier != ModelTier::Fallback
                            && !routed.receipt.failover_attempts.is_empty()
                        {
                            let first_fail = &routed.receipt.failover_attempts[0];
                            fallback_triggered = Some(FallbackTriggerInfo {
                                requested_tier: format!("{:?}", selected_tier),
                                primary_provider_id: first_fail.provider_id.clone(),
                                primary_model_id: first_fail.model_id.clone(),
                                route_id: routed.receipt.route_id.clone(),
                                provider_id: routed.receipt.provider_id.clone(),
                                model_id: if routed.response.model.trim().is_empty() {
                                    routed.receipt.model_id.clone()
                                } else {
                                    routed.response.model.clone()
                                },
                                provenance: routed.response.usage.provenance,
                                reason: first_fail.error.clone(),
                            });
                        }
                        (Ok(routed.response), prov, fmt_str, Some(routed.receipt))
                    }
                    Err(err) => {
                        let any_delta = first_token_seen.load(Ordering::Acquire);
                        if is_pre_delta_fallback_eligible(&err, any_delta)
                            && let Some(fc) = fallback_tier_cfg
                        {
                            if eligible_fallback_targets.is_empty() {
                                if blocked_paid_count > 0 {
                                    fallback_blocked = Some(FallbackBlockedInfo {
                                        requested_tier: format!("{:?}", selected_tier),
                                        primary_provider_id: primary_provider_hint,
                                        primary_model_id: primary_model_hint,
                                        reason: format!(
                                            "refused silent free-to-paid fallback escalation ({blocked_paid_count} paid target(s) skipped) after primary error: {err}"
                                        ),
                                    });
                                }
                                (Err(err), "routed".to_string(), "routed".to_string(), None)
                            } else {
                                let mut filtered_fc = fc.clone();
                                filtered_fc.targets = eligible_fallback_targets;
                                match ModelTierRouter::new(vec![filtered_fc]) {
                                    Ok(fb_router) => {
                                        match fb_router
                                            .send_routed_stream(
                                                ModelTier::Fallback,
                                                &gw_req,
                                                cancel,
                                                &on_stream_delta,
                                            )
                                            .await
                                        {
                                            Ok(routed) => {
                                                let prov = routed.receipt.provider_id.clone();
                                                let fmt_str =
                                                    format!("{:?}", routed.receipt.protocol);
                                                let resolved_model =
                                                    if routed.response.model.trim().is_empty() {
                                                        routed.receipt.model_id.clone()
                                                    } else {
                                                        routed.response.model.clone()
                                                    };
                                                fallback_triggered = Some(FallbackTriggerInfo {
                                                    requested_tier: format!("{:?}", selected_tier),
                                                    primary_provider_id: primary_provider_hint,
                                                    primary_model_id: primary_model_hint,
                                                    route_id: routed.receipt.route_id.clone(),
                                                    provider_id: prov.clone(),
                                                    model_id: resolved_model,
                                                    provenance: routed.response.usage.provenance,
                                                    reason: err.to_string(),
                                                });
                                                (
                                                    Ok(routed.response),
                                                    prov,
                                                    fmt_str,
                                                    Some(routed.receipt),
                                                )
                                            }
                                            Err(fb_err) => (
                                                Err(fb_err),
                                                "fallback".to_string(),
                                                "routed".to_string(),
                                                None,
                                            ),
                                        }
                                    }
                                    Err(_) => {
                                        (Err(err), "routed".to_string(), "routed".to_string(), None)
                                    }
                                }
                            }
                        } else {
                            (Err(err), "routed".to_string(), "routed".to_string(), None)
                        }
                    }
                }
            } else {
                let gw = active_gateway.as_ref().ok_or_else(|| {
                    SomaError::InvalidRequest("gateway not configured".to_string())
                })?;
                let primary_cfg = gw.client.config();
                let prov = primary_cfg.provider_id.clone();
                let primary_endpoint = primary_cfg.endpoint_url.clone();
                let fmt_str = format!("{:?}", gw.api_format);

                let fallback_tier_cfg = active_router
                    .as_ref()
                    .and_then(|r| r.tier_config(ModelTier::Fallback));
                let primary_is_free = is_free_or_local_model(
                    &prov,
                    &primary_model_for_trace,
                    &primary_endpoint,
                    &pricing_catalog,
                );
                let (eligible_fallback_targets, blocked_paid_count) = fallback_tier_cfg
                    .map(|fc| {
                        filter_non_escalating_fallback_targets(
                            primary_is_free,
                            &fc.targets,
                            &pricing_catalog,
                        )
                    })
                    .unwrap_or_else(|| (Vec::new(), 0));

                let primary_client = if !eligible_fallback_targets.is_empty() {
                    gw.client.clone().with_retry_policy(RetryPolicy::disabled())
                } else {
                    gw.client.clone()
                };
                let res = match gw.api_format {
                    GatewayApiFormat::OpenaiCompat => {
                        primary_client
                            .send_openai_chat_stream_cancellable(&gw_req, cancel, &on_stream_delta)
                            .await
                    }
                    GatewayApiFormat::AnthropicMessages => {
                        primary_client
                            .send_anthropic_messages_stream_cancellable(
                                &gw_req,
                                cancel,
                                &on_stream_delta,
                            )
                            .await
                    }
                    GatewayApiFormat::OpenaiResponses => {
                        primary_client
                            .send_openai_responses_stream_cancellable(
                                &gw_req,
                                cancel,
                                &on_stream_delta,
                            )
                            .await
                    }
                    GatewayApiFormat::GeminiNative => {
                        primary_client
                            .send_gemini_stream_cancellable(&gw_req, cancel, &on_stream_delta)
                            .await
                    }
                    #[allow(deprecated)]
                    GatewayApiFormat::AxonProtocol if stream => {
                        primary_client
                            .send_stream_with_callback(&gw_req, |chunk| {
                                first_token_seen.store(true, Ordering::Release);
                                let _ = delta_tx.send(BridgeEvent::TurnDelta {
                                    session_id: delta_session.clone(),
                                    turn_index,
                                    delta: chunk.to_string(),
                                });
                            })
                            .await
                    }
                    #[allow(deprecated)]
                    GatewayApiFormat::AxonProtocol => primary_client.send_request(&gw_req).await,
                };

                match res {
                    Ok(ok_resp) => (Ok(ok_resp), prov, fmt_str, None),
                    Err(primary_err) => {
                        let any_delta = first_token_seen.load(Ordering::Acquire);
                        if is_pre_delta_fallback_eligible(&primary_err, any_delta)
                            && let Some(fc) = fallback_tier_cfg
                        {
                            if eligible_fallback_targets.is_empty() {
                                if blocked_paid_count > 0 {
                                    fallback_blocked = Some(FallbackBlockedInfo {
                                        requested_tier: format!("{:?}", selected_tier),
                                        primary_provider_id: prov.clone(),
                                        primary_model_id: primary_model_for_trace.clone(),
                                        reason: format!(
                                            "refused silent free-to-paid fallback escalation ({blocked_paid_count} paid target(s) skipped) after primary error: {primary_err}"
                                        ),
                                    });
                                }
                                (Err(primary_err), prov, fmt_str, None)
                            } else {
                                let fb_cfg =
                                    TierConfig::new(ModelTier::Fallback, eligible_fallback_targets)
                                        .with_circuit_breaker(fc.circuit_breaker);
                                let fb_cfg = match &fc.reasoning_effort {
                                    Some(eff) => fb_cfg.with_reasoning_effort(eff.clone()),
                                    None => fb_cfg,
                                };
                                let fb_cfg = match fc.thinking_budget_tokens {
                                    Some(toks) => fb_cfg.with_thinking_budget_tokens(toks),
                                    None => fb_cfg,
                                };
                                match ModelTierRouter::new(vec![fb_cfg]) {
                                    Ok(fb_router) => {
                                        match fb_router
                                            .send_routed_stream(
                                                ModelTier::Fallback,
                                                &gw_req,
                                                cancel,
                                                &on_stream_delta,
                                            )
                                            .await
                                        {
                                            Ok(routed) => {
                                                let fb_prov = routed.receipt.provider_id.clone();
                                                let fb_fmt =
                                                    format!("{:?}", routed.receipt.protocol);
                                                let fb_model =
                                                    if routed.response.model.trim().is_empty() {
                                                        routed.receipt.model_id.clone()
                                                    } else {
                                                        routed.response.model.clone()
                                                    };
                                                fallback_triggered = Some(FallbackTriggerInfo {
                                                    requested_tier: format!("{:?}", selected_tier),
                                                    primary_provider_id: prov,
                                                    primary_model_id: primary_model_for_trace
                                                        .clone(),
                                                    route_id: routed.receipt.route_id.clone(),
                                                    provider_id: fb_prov.clone(),
                                                    model_id: fb_model,
                                                    provenance: routed.response.usage.provenance,
                                                    reason: primary_err.to_string(),
                                                });
                                                (
                                                    Ok(routed.response),
                                                    fb_prov,
                                                    fb_fmt,
                                                    Some(routed.receipt),
                                                )
                                            }
                                            Err(fb_err) => (Err(fb_err), prov, fmt_str, None),
                                        }
                                    }
                                    Err(_) => (Err(primary_err), prov, fmt_str, None),
                                }
                            }
                        } else {
                            (Err(primary_err), prov, fmt_str, None)
                        }
                    }
                }
            };
            if attempt == 0
                && !cancel.is_some_and(CancelToken::is_cancelled)
                && let Err(ref err) = gw_res
                && is_malformed_tool_args_error(err)
            {
                attempt += 1;
                self.emit_notification(session_id, "malformed_tool_args_retry", &err.to_string());
                gw_req
                    .plan
                    .dynamic_suffix_segments
                    .push(CanonicalSegment::new(
                        format!("malformed-tool-args-retry-t{turn_index}-r{round_index}"),
                        SegmentKind::Developer,
                        TrustTier::User,
                        false,
                        format!(
                            "[Retry] Tool call JSON was truncated/malformed ({err}). Do NOT emit a large `write_file` or multiple huge calls in one round; emit ONE smaller `edit_file` (or short `write_file` <120 lines) per round."
                        ),
                        Vec::new(),
                    ));
                gw_req.request_id = Uuid::new_v4();
                continue;
            }
            break (gw_res, resolved_provider_id, api_format_str, route_receipt);
        };
        let gw_latency_ms = gw_started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        drop(hb_guard);
        self.reconcile_model_outcome(&ledger_req_id, &gw_res, timestamp_ms);

        let resp = match gw_res {
            Ok(resp) => resp,
            Err(GatewayError::Cancelled) => {
                self.emit(BridgeEvent::TurnCancelled {
                    session_id: session_id.to_string(),
                    turn_index,
                    reason: "turn cancelled by user".to_string(),
                });
                return Err(SomaError::Gateway(GatewayError::Cancelled));
            }
            Err(err) => {
                if let Some(blocked) = fallback_blocked
                    && let Some(active) = self.sessions.write().get_mut(session_id)
                {
                    let mut fields = BTreeMap::new();
                    fields.insert(
                        "requested_tier".to_string(),
                        serde_json::Value::String(blocked.requested_tier),
                    );
                    fields.insert(
                        "primary_provider_id".to_string(),
                        serde_json::Value::String(blocked.primary_provider_id),
                    );
                    fields.insert(
                        "primary_model_id".to_string(),
                        serde_json::Value::String(blocked.primary_model_id),
                    );
                    fields.insert(
                        "reason".to_string(),
                        serde_json::Value::String(blocked.reason),
                    );
                    let _ = active.trace.emit(
                        TraceLevel::Warn,
                        timestamp_ms,
                        TraceEventKind::Custom {
                            name: "routing.fallback_blocked".to_string(),
                            fields,
                        },
                    );
                }
                self.emit(BridgeEvent::TurnFailed {
                    session_id: session_id.to_string(),
                    turn_index,
                    error: err.to_string(),
                });
                return Err(SomaError::Gateway(err));
            }
        };

        let watermark = ConfirmedWatermark {
            turn_index,
            prefix_sha256: assembly.plan.prefix_sha256.clone(),
            confirmed_segment_count: assembly.plan.stable_prefix_segments.len(),
        };
        let call_purpose = if round_index == 0 {
            CallUsagePurpose::Turn
        } else {
            CallUsagePurpose::ToolRound
        };
        let call_model_id = if resp.model.trim().is_empty() {
            route_receipt
                .as_ref()
                .map(|r| r.model_id.clone())
                .unwrap_or_else(|| primary_model_for_trace.clone())
        } else {
            resp.model.clone()
        };
        let mut call_usage = CallUsageRecord {
            call_id: resp.request_id.to_string(),
            session_id: session_id.to_string(),
            turn_index,
            round_index,
            purpose: call_purpose,
            provider_id: resolved_provider_id.clone(),
            model_id: call_model_id.clone(),
            api_format: api_format_str.clone(),
            input_tokens: resp.usage.total_input_tokens,
            cached_input_tokens: resp.usage.cached_input_tokens,
            cache_creation_tokens: resp.usage.cache_creation_input_tokens,
            output_tokens: resp.usage.output_tokens,
            reasoning_tokens: None,
            latency_ms: gw_latency_ms,
            provenance: resp.usage.provenance,
            estimated_cost_usd: None,
            timestamp_ms,
        };
        let budget_result = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            match active
                .budget
                .record_call_usage_priced(call_usage.clone(), &pricing_catalog)
            {
                Ok(priced) => {
                    call_usage.estimated_cost_usd = priced.computed_cost_usd;
                    let cost_micros = priced.computed_cost_usd.and_then(usd_to_micros);
                    active
                        .budget
                        .record_receipt(&resp.usage, cost_micros)
                        .map_err(|err| SomaError::Budget(err.to_string()))?;
                    active.cut_usage.observe_receipt(&resp.usage);
                    if !compacted && assembly.plan.dynamic_suffix_segments.is_empty() {
                        let _ = active.calibrator.record_settled_input_usage(
                            assembly.prefix_identity.clone(),
                            &resp.usage,
                        );
                    }
                    if let Some(ref fb) = fallback_triggered {
                        let mut fields = BTreeMap::new();
                        fields.insert(
                            "requested_tier".to_string(),
                            serde_json::Value::String(fb.requested_tier.clone()),
                        );
                        fields.insert(
                            "resolved_tier".to_string(),
                            serde_json::Value::String("Fallback".to_string()),
                        );
                        fields.insert(
                            "primary_provider_id".to_string(),
                            serde_json::Value::String(fb.primary_provider_id.clone()),
                        );
                        fields.insert(
                            "primary_model_id".to_string(),
                            serde_json::Value::String(fb.primary_model_id.clone()),
                        );
                        fields.insert(
                            "route_id".to_string(),
                            serde_json::Value::String(fb.route_id.clone()),
                        );
                        fields.insert(
                            "provider_id".to_string(),
                            serde_json::Value::String(fb.provider_id.clone()),
                        );
                        fields.insert(
                            "model_id".to_string(),
                            serde_json::Value::String(fb.model_id.clone()),
                        );
                        fields.insert(
                            "provenance".to_string(),
                            serde_json::Value::String(format!("{:?}", fb.provenance)),
                        );
                        fields.insert(
                            "reason".to_string(),
                            serde_json::Value::String(fb.reason.clone()),
                        );
                        fields.insert("pre_delta".to_string(), serde_json::Value::Bool(true));
                        active.trace.emit(
                            TraceLevel::Warn,
                            timestamp_ms,
                            TraceEventKind::Custom {
                                name: "routing.fallback_triggered".to_string(),
                                fields,
                            },
                        )?;
                    }
                    if let Some(ref receipt) = route_receipt {
                        let mut fields = BTreeMap::new();
                        fields.insert(
                            "requested_tier".to_string(),
                            serde_json::Value::String(format!("{:?}", receipt.requested_tier)),
                        );
                        fields.insert(
                            "resolved_tier".to_string(),
                            serde_json::Value::String(format!("{:?}", receipt.resolved_tier)),
                        );
                        fields.insert(
                            "route_id".to_string(),
                            serde_json::Value::String(receipt.route_id.clone()),
                        );
                        fields.insert(
                            "provider_id".to_string(),
                            serde_json::Value::String(receipt.provider_id.clone()),
                        );
                        fields.insert(
                            "model_id".to_string(),
                            serde_json::Value::String(receipt.model_id.clone()),
                        );
                        fields.insert(
                            "failover_count".to_string(),
                            serde_json::Value::from(receipt.failover_attempts.len() as u64),
                        );
                        active.trace.emit(
                            TraceLevel::Info,
                            timestamp_ms,
                            TraceEventKind::Custom {
                                name: "routing.executed".to_string(),
                                fields,
                            },
                        )?;
                    }
                    active.trace.emit(
                        TraceLevel::Info,
                        timestamp_ms,
                        TraceEventKind::UsageObserved {
                            provider_id: resolved_provider_id.clone(),
                            model_id: resp.model.clone(),
                            request_id: resp.request_id,
                            receipt: resp.usage.clone(),
                        },
                    )?;
                    active.trace.emit(
                        TraceLevel::Info,
                        timestamp_ms,
                        TraceEventKind::CallUsageRecorded {
                            call_id: call_usage.call_id.clone(),
                            turn_index: call_usage.turn_index,
                            round_index: call_usage.round_index,
                            purpose: format!("{:?}", call_usage.purpose),
                            provider_id: call_usage.provider_id.clone(),
                            model_id: call_usage.model_id.clone(),
                            api_format: api_format_str,
                            input_tokens: call_usage.input_tokens,
                            cached_input_tokens: call_usage.cached_input_tokens,
                            cache_creation_tokens: call_usage.cache_creation_tokens,
                            output_tokens: call_usage.output_tokens,
                            reasoning_tokens: call_usage.reasoning_tokens,
                            latency_ms: call_usage.latency_ms,
                            provenance: call_usage.provenance,
                            estimated_cost_usd: call_usage.estimated_cost_usd,
                        },
                    )?;
                    if !resp.output_text.trim().is_empty() || !resp.tool_calls.is_empty() {
                        let tool_call_metas: Vec<ToolCallMeta> = resp
                            .tool_calls
                            .iter()
                            .map(ToolCallMeta::from_request)
                            .collect();
                        let assistant_seg = CanonicalSegment::new(
                            format!("assistant-t{turn_index}"),
                            SegmentKind::AssistantMessage,
                            TrustTier::Agent,
                            false,
                            resp.output_text.clone(),
                            Vec::new(),
                        )
                        .with_tool_calls(tool_call_metas);
                        active.ledger.append_event(
                            timestamp_ms,
                            RolloutEvent::TurnAppended {
                                turn_index,
                                segments: vec![assistant_seg],
                            },
                        )?;
                    }
                    active.ledger.append_event(
                        timestamp_ms,
                        RolloutEvent::UsageRecorded {
                            turn_index,
                            receipt: resp.usage.clone(),
                        },
                    )?;
                    active.ledger.append_event(
                        timestamp_ms,
                        RolloutEvent::WatermarkConfirmed {
                            watermark: watermark.clone(),
                        },
                    )?;
                    Ok(())
                }
                Err(err) => Err(SomaError::Budget(err.to_string())),
            }
        };
        if let Err(err) = budget_result {
            self.emit(BridgeEvent::TurnFailed {
                session_id: session_id.to_string(),
                turn_index,
                error: err.to_string(),
            });
            return Err(err);
        }

        self.emit(BridgeEvent::CallUsageRecorded {
            session_id: session_id.to_string(),
            record: call_usage,
        });
        self.emit(BridgeEvent::TurnCompleted {
            session_id: session_id.to_string(),
            turn_index,
            output_text: resp.output_text.clone(),
            usage: resp.usage.clone(),
            confirmed_watermark: watermark.clone(),
        });

        // Auto-surface a Plan Review item when a PlanOnly turn produces an actionable plan
        // (skip when submit_plan already created a pending review item).
        let already_has_pending_review = self
            .sessions
            .read()
            .get(session_id)
            .and_then(|a| a.pending_plan_review.as_ref())
            .is_some_and(|p| p.status == crate::PlanReviewStatus::Pending);
        if session_perm_mode == crate::PermissionMode::PlanOnly
            && !already_has_pending_review
            && !resp.output_text.trim().is_empty()
            && resp.tool_calls.is_empty()
        {
            let steps: Vec<String> = resp
                .output_text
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
            let _ = self.create_plan_review(
                session_id,
                crate::CreatePlanReviewRequest {
                    title: format!("Plan from Turn #{turn_index}"),
                    summary: resp.output_text.chars().take(600).collect(),
                    steps,
                    timestamp_ms,
                },
            );
        }

        Ok((
            TurnOutcome {
                turn_index,
                plan: assembly.plan,
                output_text: Some(resp.output_text),
                usage: Some(resp.usage),
                confirmed_watermark: Some(watermark),
                compacted,
                recalled_memory_ids: assembly.recalled_memory_ids,
            },
            resp.tool_calls,
        ))
    }

    fn record_model_dispatch(
        &self,
        request_id: &str,
        session_id: &str,
        model: &str,
        provider_id: &str,
        timestamp_ms: u64,
    ) {
        let task_id = self
            .tasks
            .list_tasks(Some(crate::TaskState::Running), None, None)
            .into_iter()
            .find(|t| t.session_id.as_deref() == Some(session_id))
            .map(|t| t.id);
        let _ = self
            .model_requests
            .record_dispatched(crate::ModelRequestDispatch {
                request_id: request_id.to_string(),
                task_id,
                session_id: session_id.to_string(),
                model: model.to_string(),
                provider_id: provider_id.to_string(),
                dispatched_at_ms: timestamp_ms,
            });
    }

    fn reconcile_model_outcome(
        &self,
        request_id: &str,
        gw_res: &Result<axon_protocol::GatewayResponse, GatewayError>,
        timestamp_ms: u64,
    ) {
        let (status, input_tokens, output_tokens, error) = match gw_res {
            Ok(resp) => (
                crate::ModelRequestStatus::Succeeded,
                resp.usage.total_input_tokens.unwrap_or(0),
                resp.usage.output_tokens.unwrap_or(0),
                None,
            ),
            Err(GatewayError::Cancelled) => (
                crate::ModelRequestStatus::Cancelled,
                0,
                0,
                Some("cancelled".to_string()),
            ),
            Err(err) => (
                crate::ModelRequestStatus::Failed,
                0,
                0,
                Some(crate::redact_diagnostics_text(&err.to_string())),
            ),
        };
        let _ = self
            .model_requests
            .reconcile_outcome(crate::ModelRequestOutcome {
                request_id: request_id.to_string(),
                status,
                input_tokens,
                output_tokens,
                error,
                reconciled_at_ms: timestamp_ms,
            });
    }
}
