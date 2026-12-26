use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use axon_budget::{CalibrationInvalidationReason, CallUsagePurpose, CallUsageRecord};
use axon_client_context::ContextAssemblyRequest;
use axon_gateway::{CancelToken, GatewayError, OpenAiStreamDelta};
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
use super::{
    ActiveCancelGuard, BUILTIN_HARNESS_SYSTEM_PROMPT, DEFAULT_INLINE_TOOL_BUDGET, DoomLoopGuard,
    MAX_AGENTS_MD_BYTES, MAX_CONCURRENT_READONLY_TOOLS, SessionBridge, tool_args_sha256,
};
use crate::{
    BridgeEvent, GatewayApiFormat, HookEventV1, MAX_ALLOWED_AUTO_TOOL_ROUNDS, SomaError,
    SubmitTurnRequest, TurnOutcome,
};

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
        validate_session_id(session_id)?;
        require_non_empty("content", &req.content)?;

        let cancel = CancelToken::new();
        let _cancel_guard = self.register_active_cancel(session_id, cancel.clone());
        let max_rounds = req
            .max_tool_rounds
            .unwrap_or_else(|| self.max_auto_tool_rounds())
            .clamp(1, MAX_ALLOWED_AUTO_TOOL_ROUNDS);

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
                &req.requested_tool_names,
                req.stream,
                req.timestamp_ms,
                max_rounds,
                &cancel,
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
        requested_tool_names: &[String],
        stream: bool,
        timestamp_ms: u64,
        max_rounds: usize,
        cancel: &CancelToken,
    ) -> Result<TurnOutcome, SomaError> {
        let mut round = 0usize;
        let mut doom_guard = DoomLoopGuard::default();

        while !tool_calls.is_empty() && round < max_rounds {
            if cancel.is_cancelled() {
                self.emit(BridgeEvent::TurnCancelled {
                    session_id: session_id.to_string(),
                    turn_index: outcome.turn_index,
                    reason: "turn cancelled by user".to_string(),
                });
                return Ok(outcome);
            }

            let mut any_pending_approval = false;
            let mut ready_calls = Vec::new();
            for call in tool_calls {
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
                    Ok(PreparedToolCall::Execute(prepared)) => {
                        ready_calls.push(prepared);
                    }
                    Err(_) => {}
                }
            }

            let mut round_records: Vec<(String, String, bool)> = Vec::new();
            let mut idx = 0usize;
            while idx < ready_calls.len() {
                if cancel.is_cancelled() {
                    self.emit(BridgeEvent::TurnCancelled {
                        session_id: session_id.to_string(),
                        turn_index: outcome.turn_index,
                        reason: "turn cancelled by user".to_string(),
                    });
                    return Ok(outcome);
                }

                if ready_calls[idx].access_mode == ToolAccessMode::ReadOnly
                    && !is_session_builtin_tool(&ready_calls[idx].tool_name)
                {
                    let start = idx;
                    while idx < ready_calls.len()
                        && ready_calls[idx].access_mode == ToolAccessMode::ReadOnly
                        && !is_session_builtin_tool(&ready_calls[idx].tool_name)
                    {
                        idx += 1;
                    }
                    let batch = &ready_calls[start..idx];
                    if batch.len() == 1 {
                        let call = &batch[0];
                        let args_hash = tool_args_sha256(&call.arguments);
                        if let Ok(res) = self
                            .execute_and_record_tool_async(
                                session_id,
                                outcome.turn_index,
                                call.clone(),
                                timestamp_ms,
                                Some(cancel),
                            )
                            .await
                        {
                            let ok = res.result.as_ref().is_some_and(|r| r.ok);
                            round_records.push((call.tool_name.clone(), args_hash, ok));
                        }
                    } else {
                        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_READONLY_TOOLS));
                        let mut join_set = JoinSet::new();
                        for (offset, call) in batch.iter().cloned().enumerate() {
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
                                let res = tokio::task::spawn_blocking(move || {
                                    execute_tool_call_blocking_with_hooks(
                                        ops.as_ref(),
                                        mcp.as_ref(),
                                        &call_for_blocking,
                                        DEFAULT_INLINE_TOOL_BUDGET,
                                        Some(&cancel_tok),
                                        Some(&events_tx),
                                        Some(&sess_id),
                                    )
                                })
                                .await
                                .map_err(|err| {
                                    SomaError::Io(format!("tool execution join failed: {err}"))
                                })?;
                                Ok::<_, SomaError>((offset, call, res))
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
                        completed.sort_by_key(|(offset, _, _)| *offset);

                        for (_, call, exec_res) in completed {
                            if let Ok((exec, degraded)) = exec_res {
                                if let Some((ext_id, diag)) = degraded {
                                    self.handle_mcp_degraded(&ext_id, diag);
                                }
                                let ok = exec.ok;
                                let args_hash = tool_args_sha256(&call.arguments);
                                let _ = self.record_tool_execution(
                                    session_id,
                                    outcome.turn_index,
                                    &call,
                                    exec,
                                    timestamp_ms,
                                )?;
                                round_records.push((call.tool_name.clone(), args_hash, ok));
                            }
                        }
                    }
                } else {
                    let call = &ready_calls[idx];
                    idx += 1;
                    let args_hash = tool_args_sha256(&call.arguments);
                    if let Ok(res) = self
                        .execute_and_record_tool_async(
                            session_id,
                            outcome.turn_index,
                            call.clone(),
                            timestamp_ms,
                            Some(cancel),
                        )
                        .await
                    {
                        let ok = res.result.as_ref().is_some_and(|r| r.ok);
                        round_records.push((call.tool_name.clone(), args_hash, ok));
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
                        tool_name: round_records.last().map(|(name, _, _)| name.clone()),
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
                self.emit(BridgeEvent::TurnFailed {
                    session_id: session_id.to_string(),
                    turn_index: outcome.turn_index,
                    error: doom_reason,
                });
                break;
            }

            if any_pending_approval {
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
        let active_gateway = if dry_run {
            None
        } else {
            let guard = self.gateway.read().clone();
            if guard.is_none() {
                return Err(SomaError::InvalidRequest(
                    "gateway is not configured; pass dry_run=true or configure /v1/gateway"
                        .to_string(),
                ));
            }
            guard
        };

        let (_, _) = self.ensure_loaded(session_id)?;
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
        let (turn_index, assembly, gw_req_model, stage_fold_notice) = {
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
            let model_for_gw = active_gateway
                .as_ref()
                .map(|gw| {
                    if snap.model_id == "axon-default" || snap.model_id == "unconfigured" {
                        gw.client.config().default_model.clone()
                    } else {
                        snap.model_id.clone()
                    }
                })
                .unwrap_or_else(|| snap.model_id.clone());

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
                content: BUILTIN_HARNESS_SYSTEM_PROMPT.to_string(),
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
                && active_gateway.as_ref().is_some_and(|gw| {
                    matches!(
                        gw.api_format,
                        GatewayApiFormat::OpenaiCompat
                            | GatewayApiFormat::AnthropicMessages
                            | GatewayApiFormat::OpenaiResponses
                            | GatewayApiFormat::GeminiNative
                    )
                }) {
                let mut names: Vec<String> =
                    self.ops.all_schemas().into_iter().map(|s| s.name).collect();
                names.extend(self.mcp.all_schemas().into_iter().map(|s| s.name));
                names
            } else {
                requested_tool_names
            };
            if active.last_model_id != model_for_gw {
                active
                    .calibrator
                    .invalidate(CalibrationInvalidationReason::ModelSwitched);
                active.last_model_id = model_for_gw.clone();
            }
            let assemble_req = ContextAssemblyRequest {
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
            let mut outcome = self
                .orchestrator
                .assemble(
                    &assemble_req,
                    &*attachments_guard,
                    &ops_view,
                    Some(&*memory_guard),
                    Some(&active.budget),
                )
                .map_err(|err| SomaError::Context(err.to_string()))?;
            drop(attachments_guard);
            drop(memory_guard);

            let stage_fold_notice = Self::apply_live_cut_and_hard_cap(
                active,
                &snap,
                &model_for_gw,
                turn_index,
                user_content.is_some(),
                &mut outcome,
                timestamp_ms,
            )?;
            active.last_plan_id = Some(outcome.plan.plan_id);
            (turn_index, outcome, model_for_gw, stage_fold_notice)
        };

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

        let gw = active_gateway
            .ok_or_else(|| SomaError::InvalidRequest("gateway not configured".to_string()))?;
        let mut gw_req = GatewayRequest {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            model: gw_req_model,
            plan: assembly.plan.clone(),
            stream: stream
                || matches!(
                    gw.api_format,
                    GatewayApiFormat::OpenaiCompat
                        | GatewayApiFormat::AnthropicMessages
                        | GatewayApiFormat::OpenaiResponses
                        | GatewayApiFormat::GeminiNative
                ),
            max_output_tokens: None,
            temperature: None,
            reasoning_effort: gw.reasoning_effort.clone(),
            thinking_budget_tokens: gw.thinking_budget_tokens,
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

        let delta_tx = self.events.clone();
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
        let gw_started = Instant::now();
        let gw_res = match gw.api_format {
            GatewayApiFormat::OpenaiCompat => {
                gw.client
                    .send_openai_chat_stream_cancellable(&gw_req, cancel, on_stream_delta)
                    .await
            }
            GatewayApiFormat::AnthropicMessages => {
                gw.client
                    .send_anthropic_messages_stream_cancellable(&gw_req, cancel, on_stream_delta)
                    .await
            }
            GatewayApiFormat::OpenaiResponses => {
                gw.client
                    .send_openai_responses_stream_cancellable(&gw_req, cancel, on_stream_delta)
                    .await
            }
            GatewayApiFormat::GeminiNative => {
                gw.client
                    .send_gemini_stream_cancellable(&gw_req, cancel, on_stream_delta)
                    .await
            }
            #[allow(deprecated)]
            GatewayApiFormat::AxonProtocol if stream => {
                gw.client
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
            GatewayApiFormat::AxonProtocol => gw.client.send_request(&gw_req).await,
        };
        let gw_latency_ms = gw_started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        drop(hb_guard);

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
        let api_format_str = format!("{:?}", gw.api_format);
        let call_usage = CallUsageRecord {
            call_id: resp.request_id.to_string(),
            session_id: session_id.to_string(),
            turn_index,
            round_index,
            purpose: call_purpose,
            provider_id: gw.client.config().provider_id.clone(),
            model_id: resp.model.clone(),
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
        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active
                .budget
                .record_receipt(&resp.usage, None)
                .map_err(|err| SomaError::Budget(err.to_string()))?;
            active.budget.record_call_usage(call_usage.clone());
            active.cut_usage.observe_receipt(&resp.usage);
            if !compacted {
                let _ = active
                    .calibrator
                    .record_settled_input_usage(assembly.prefix_identity.clone(), &resp.usage);
            }
            active.trace.emit(
                TraceLevel::Info,
                timestamp_ms,
                TraceEventKind::UsageObserved {
                    provider_id: gw.client.config().provider_id.clone(),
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
}
