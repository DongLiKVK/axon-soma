use std::collections::HashSet;
use std::time::Instant;

use axon_budget::{CalibrationInvalidationReason, CallUsagePurpose, CallUsageRecord};
use axon_cache::CacheBreakpointPolicy;
use axon_client_context::ContextAssemblyOutcome;
use axon_live_cut::{
    AtomicCancelSignal, CancelSignal, CompactionCircuitBreaker, CompactionRequest, CutPhase,
    DeterministicLocalSummarizer, LiveCutError, LiveCutPolicy, compact_prompt_with_shadow,
    estimate_tokens, execute_stage_fold, maybe_build_stage_fold_notice_with_estimate,
    needs_hard_cap_fallback_with_estimate, run_compaction_with_guaranteed_closure,
};
use axon_memory::{TrajectoryEventKind, TrajectoryOutcomeEvent};
use axon_observability::{
    SpineDecisionKind, SpineDecisionRecord, TraceEventKind, TraceLevel, TraceSink,
};
use axon_protocol::{AttributedFragment, CanonicalSegment, SegmentKind, TrustTier};
use axon_session::{RolloutEvent, SessionSnapshot};
use uuid::Uuid;

use super::session_ops::validate_session_id;
use super::{ActiveSession, SessionBridge};
use crate::{
    BridgeEvent, CompactSessionRequest, CompactSessionResponse, SomaError, ToolExecutionOutput,
};

impl SessionBridge {
    /// Explicitly folds older foldable history segments into a durable stage summary backed by the session's Shadow Vault.
    pub fn compact_session(
        &self,
        session_id: &str,
        req: CompactSessionRequest,
    ) -> Result<CompactSessionResponse, SomaError> {
        self.compact_session_cancellable(session_id, req, None)
    }

    /// Runs compaction with guaranteed `CompactionStarted`/`CompactionFinished` closure and lock release.
    /// User Stop cancellations NEVER increment circuit-breaker failure or thrash counters.
    pub fn compact_session_cancellable(
        &self,
        session_id: &str,
        req: CompactSessionRequest,
        cancel: Option<&dyn CancelSignal>,
    ) -> Result<CompactSessionResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;

        let compaction_id = format!("cmp_{}", Uuid::new_v4().simple());
        let (lock, mut breaker, turn_index, history_segs, shadow_vault) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let turn_index = active.turn_count();
            let history_segs: Vec<CanonicalSegment> = active
                .history_fragments()
                .into_iter()
                .map(fragment_to_canonical_segment)
                .collect();
            (
                active.compaction_lock.clone(),
                active.compaction_breaker.clone(),
                turn_index,
                history_segs,
                active.shadow.clone(),
            )
        };

        if let Err(err) = breaker.check_allowed() {
            return Ok(CompactSessionResponse {
                ok: false,
                folded: false,
                fold_id: None,
                shadow_ref: None,
                replaced_count: 0,
                summary_preview: format!("circuit breaker open: {err}"),
            });
        }

        let trigger_reason = req
            .title
            .clone()
            .unwrap_or_else(|| "manual_compact".to_string());
        let pre_compact_report = self.run_session_hooks(
            session_id,
            crate::HookEventV1::PreCompact,
            None,
            serde_json::json!({
                "event": "pre_compact",
                "session_id": session_id,
                "turn_index": turn_index,
                "trigger_reason": trigger_reason,
                "segment_count": history_segs.len(),
            }),
        );
        if let crate::HookDecision::Deny { reason } = pre_compact_report.decision {
            return Ok(CompactSessionResponse {
                ok: true,
                folded: false,
                fold_id: None,
                shadow_ref: None,
                replaced_count: 0,
                summary_preview: format!("blocked by pre_compact hook: {reason}"),
            });
        }
        {
            let mut sessions = self.sessions.write();
            sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?
                .ledger
                .append_event(
                    req.timestamp_ms,
                    RolloutEvent::CompactionStarted {
                        compaction_id: compaction_id.clone(),
                        turn_index,
                        trigger_reason: trigger_reason.clone(),
                    },
                )?;
        }
        self.emit(BridgeEvent::CompactionStarted {
            session_id: session_id.to_string(),
            compaction_id: compaction_id.clone(),
            turn_index,
            trigger_reason,
        });

        let policy = LiveCutPolicy::default();
        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("stage-fold")
            .to_string();
        let explicit_summary = req
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let session_id_owned = session_id.to_string();
        let compaction_id_owned = compaction_id.clone();

        let closure_outcome = run_compaction_with_guaranteed_closure(
            &lock,
            &mut breaker,
            &compaction_id,
            cancel,
            || {
                let foldable = select_foldable_segments(&history_segs);
                if foldable.is_empty() {
                    return Ok(None);
                }
                let vault = shadow_vault.as_ref().ok_or_else(|| {
                    LiveCutError::ShadowWriteFailed("shadow vault unavailable".to_string())
                })?;
                if cancel.is_some_and(CancelSignal::is_cancelled) {
                    return Err(LiveCutError::CancelledByUser);
                }
                let summarizer = DeterministicLocalSummarizer;
                let fold_req = axon_live_cut::FoldSummaryRequest {
                    session_id: session_id_owned.clone(),
                    turn_index,
                    title_hint: Some(title.clone()),
                    segments: foldable.to_vec(),
                    max_summary_bytes: policy.max_summary_bytes,
                };
                if explicit_summary.is_none() {
                    let _ = axon_live_cut::FoldSummarizer::summarize_fold_cancellable(
                        &summarizer,
                        &fold_req,
                        cancel,
                    )?;
                }
                if cancel.is_some_and(CancelSignal::is_cancelled) {
                    return Err(LiveCutError::CancelledByUser);
                }
                let fold = execute_stage_fold(
                    vault,
                    &session_id_owned,
                    turn_index,
                    &title,
                    foldable,
                    explicit_summary.as_deref(),
                    &summarizer,
                    policy.max_summary_bytes,
                    req.timestamp_ms,
                )?;
                Ok(Some(fold))
            },
            |status| {
                // Detached closure path: never gated on the cancelled token.
                let detail = match status {
                    axon_session::CompactionTerminalStatus::CancelledByUser => {
                        Some("cancelled by user".to_string())
                    }
                    _ => None,
                };
                let append_res = {
                    let mut sessions = self.sessions.write();
                    sessions.get_mut(&session_id_owned).map(|active| {
                        active.ledger.append_compaction_closure(
                            req.timestamp_ms,
                            compaction_id_owned.clone(),
                            turn_index,
                            status,
                            None,
                            detail.clone(),
                        )
                    })
                };
                self.emit(BridgeEvent::CompactionFinished {
                    session_id: session_id_owned.clone(),
                    compaction_id: compaction_id_owned.clone(),
                    turn_index,
                    status,
                    fold_id: None,
                    detail,
                });
                match append_res {
                    Some(Ok(_)) => Ok(()),
                    Some(Err(err)) => Err(LiveCutError::Session(err)),
                    None => Err(LiveCutError::InvalidRequest(
                        "session vanished during compaction closure".to_string(),
                    )),
                }
            },
        );

        let work_res = match closure_outcome {
            Ok(outcome) => outcome.result,
            Err(err) => Err(err),
        };
        let response = match work_res {
            Ok(Some(fold)) => {
                let tokens_before = estimate_tokens(&history_segs, policy.chars_per_token_estimate);
                let replaced: HashSet<&str> = fold
                    .replaced_segment_ids
                    .iter()
                    .map(String::as_str)
                    .collect();
                let mut after_segs: Vec<CanonicalSegment> = history_segs
                    .iter()
                    .filter(|seg| !replaced.contains(seg.segment_id.as_str()))
                    .cloned()
                    .collect();
                after_segs.push(fold.summary_segment.clone());
                let tokens_after = estimate_tokens(&after_segs, policy.chars_per_token_estimate);
                let saved = tokens_before.saturating_sub(tokens_after);

                let mut sessions = self.sessions.write();
                let active = sessions
                    .get_mut(session_id)
                    .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
                active.compaction_breaker = breaker;
                active
                    .calibrator
                    .invalidate(CalibrationInvalidationReason::Compaction);
                active.ledger.append_event(
                    req.timestamp_ms,
                    RolloutEvent::ContextFolded {
                        turn_index,
                        fold_id: fold.fold_id.clone(),
                        replaced_segment_ids: fold.replaced_segment_ids.clone(),
                        summary_segment: fold.summary_segment.clone(),
                    },
                )?;
                let seq = active.spine_log.records().len() as u64 + 1;
                active.spine_log.append(SpineDecisionRecord {
                    seq,
                    session_id: session_id.to_string(),
                    timestamp_ms: req.timestamp_ms,
                    turn_index,
                    kind: SpineDecisionKind::StageFold,
                    estimated_tokens_before: tokens_before,
                    estimated_tokens_after: tokens_after,
                    estimated_saved_tokens: saved,
                    estimated_rewrite_tokens: tokens_after,
                    shadow_ref: Some(fold.shadow_ref.clone()),
                    reason: format!(
                        "stage fold '{title}' replaced {} segments (catalog={})",
                        fold.replaced_segment_ids.len(),
                        fold.catalog_count
                    ),
                })?;
                active.cut_usage.record_cut_event(
                    fold.fold_id.clone(),
                    turn_index,
                    saved,
                    tokens_after,
                );

                CompactSessionResponse {
                    ok: true,
                    folded: true,
                    fold_id: Some(fold.fold_id),
                    shadow_ref: Some(fold.shadow_ref),
                    replaced_count: fold.replaced_segment_ids.len(),
                    summary_preview: fold.summary_segment.content,
                }
            }
            Ok(None) => {
                if let Some(active) = self.sessions.write().get_mut(session_id) {
                    active.compaction_breaker = breaker;
                }
                CompactSessionResponse {
                    ok: true,
                    folded: false,
                    fold_id: None,
                    shadow_ref: None,
                    replaced_count: 0,
                    summary_preview: "no foldable segments available".to_string(),
                }
            }
            Err(LiveCutError::CancelledByUser) => {
                if let Some(active) = self.sessions.write().get_mut(session_id) {
                    active.compaction_breaker = breaker;
                }
                CompactSessionResponse {
                    ok: false,
                    folded: false,
                    fold_id: None,
                    shadow_ref: None,
                    replaced_count: 0,
                    summary_preview:
                        "compaction cancelled by user (lock released, breaker unchanged)"
                            .to_string(),
                }
            }
            Err(err) => {
                if let Some(active) = self.sessions.write().get_mut(session_id) {
                    active.compaction_breaker = breaker;
                }
                CompactSessionResponse {
                    ok: false,
                    folded: false,
                    fold_id: None,
                    shadow_ref: None,
                    replaced_count: 0,
                    summary_preview: format!("fail-closed: stage fold failed: {err}"),
                }
            }
        };
        Ok(response)
    }

    /// Returns compaction breaker telemetry and lock state for a session.
    pub fn compaction_status(
        &self,
        session_id: &str,
    ) -> Result<(bool, CompactionCircuitBreaker, bool), SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok((
            active.compaction_lock.is_locked(),
            active.compaction_breaker.clone(),
            active.ledger.has_open_compaction(),
        ))
    }

    /// Triggers an async compact with optional cooperative cancellation token (detached closure).
    pub async fn compact_session_async(
        &self,
        session_id: &str,
        req: CompactSessionRequest,
        cancel_signal: Option<AtomicCancelSignal>,
    ) -> Result<CompactSessionResponse, SomaError> {
        let cancel_ref = cancel_signal.as_ref().map(|s| s as &dyn CancelSignal);
        self.compact_session_cancellable(session_id, req, cancel_ref)
    }

    /// Async compaction using `GatewayFoldSummarizer` when a runtime gateway is configured,
    /// falling back cleanly to `DeterministicLocalSummarizer` on error/timeout/cancel.
    pub async fn compact_session_with_gateway(
        &self,
        session_id: &str,
        mut req: CompactSessionRequest,
    ) -> Result<CompactSessionResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let has_explicit = req.summary.as_deref().is_some_and(|s| !s.trim().is_empty());
        let active_gw = self.gateway.read().clone();
        let active_router = self.tier_router.read().clone();
        let router_has_fast = active_router.as_ref().is_some_and(|r| {
            r.tier_config(axon_gateway::ModelTier::Fast).is_some()
                || r.tier_config(axon_gateway::ModelTier::Fallback).is_some()
        });
        if !has_explicit && (router_has_fast || active_gw.is_some()) {
            let (turn_index, history_segs) = {
                let sessions = self.sessions.read();
                let active = sessions
                    .get(session_id)
                    .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
                (
                    active.turn_count(),
                    active
                        .history_fragments()
                        .into_iter()
                        .map(fragment_to_canonical_segment)
                        .collect::<Vec<_>>(),
                )
            };
            let foldable = select_foldable_segments(&history_segs);
            if !foldable.is_empty() {
                let fold_req = axon_live_cut::FoldSummaryRequest {
                    session_id: session_id.to_string(),
                    turn_index,
                    title_hint: req.title.clone(),
                    segments: foldable.to_vec(),
                    max_summary_bytes: LiveCutPolicy::default().max_summary_bytes,
                };
                let started = Instant::now();
                let (result, meta_opt, used_fallback) = if router_has_fast
                    && let Some(router) = active_router.as_ref()
                {
                    let (res, usage_and_route, fb) = crate::summarizer::summarize_fold_with_router(
                        router,
                        axon_gateway::ModelTier::Fast,
                        &fold_req,
                        None,
                        crate::summarizer::DEFAULT_SUMMARY_TIMEOUT_MS,
                    )
                    .await;
                    let meta = usage_and_route.map(|(usage, route)| {
                        (
                            usage,
                            route.provider_id,
                            route.model_id,
                            format!("{:?}", route.protocol),
                        )
                    });
                    (res, meta, fb)
                } else if let Some(gw) = active_gw {
                    let model_id = gw.client.config().default_model.clone();
                    let provider_id = gw.client.config().provider_id.clone();
                    let api_format = gw.api_format;
                    let summarizer = crate::summarizer::GatewayFoldSummarizer::new(
                        gw.client,
                        api_format,
                        model_id.clone(),
                    );
                    let (res, usage_opt, fb) =
                        summarizer.summarize_with_fallback(&fold_req, None).await;
                    let meta = usage_opt
                        .map(|usage| (usage, provider_id, model_id, format!("{api_format:?}")));
                    (res, meta, fb)
                } else {
                    (
                        axon_live_cut::FoldSummaryResult {
                            title: "stage-fold".to_string(),
                            summary: String::new(),
                            key_points: Vec::new(),
                        },
                        None,
                        true,
                    )
                };
                let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                if !used_fallback {
                    req.summary = Some(result.summary);
                }
                if let Some((usage, provider_id, model_id, api_format_str)) = meta_opt {
                    let mut rec = CallUsageRecord {
                        call_id: format!("cmp-{}", Uuid::new_v4().simple()),
                        session_id: session_id.to_string(),
                        turn_index,
                        round_index: 0,
                        purpose: CallUsagePurpose::CompactionSummary,
                        provider_id,
                        model_id,
                        api_format: api_format_str,
                        input_tokens: usage.total_input_tokens,
                        cached_input_tokens: usage.cached_input_tokens,
                        cache_creation_tokens: usage.cache_creation_input_tokens,
                        output_tokens: usage.output_tokens,
                        reasoning_tokens: None,
                        latency_ms,
                        provenance: usage.provenance,
                        estimated_cost_usd: None,
                        timestamp_ms: req.timestamp_ms,
                    };
                    let catalog = self.pricing_catalog.read().clone();
                    if let Some(active) = self.sessions.write().get_mut(session_id) {
                        if let Ok(priced) = active
                            .budget
                            .record_call_usage_priced(rec.clone(), &catalog)
                        {
                            rec.estimated_cost_usd = priced.computed_cost_usd;
                        } else {
                            active.budget.record_call_usage(rec.clone());
                        }
                        let _ = active.trace.emit(
                            TraceLevel::Info,
                            req.timestamp_ms,
                            TraceEventKind::CallUsageRecorded {
                                call_id: rec.call_id.clone(),
                                turn_index: rec.turn_index,
                                round_index: rec.round_index,
                                purpose: format!("{:?}", rec.purpose),
                                provider_id: rec.provider_id.clone(),
                                model_id: rec.model_id.clone(),
                                api_format: rec.api_format.clone(),
                                input_tokens: rec.input_tokens,
                                cached_input_tokens: rec.cached_input_tokens,
                                cache_creation_tokens: rec.cache_creation_tokens,
                                output_tokens: rec.output_tokens,
                                reasoning_tokens: rec.reasoning_tokens,
                                latency_ms: rec.latency_ms,
                                provenance: rec.provenance,
                                estimated_cost_usd: rec.estimated_cost_usd,
                            },
                        );
                    }
                    self.emit(BridgeEvent::CallUsageRecorded {
                        session_id: session_id.to_string(),
                        record: rec,
                    });
                }
            }
        }
        self.compact_session_cancellable(session_id, req, None)
    }

    /// Applies L2 live-cut compaction and optional hard-cap shadow folding to an assembled turn.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_live_cut_and_hard_cap(
        active: &mut ActiveSession,
        snap: &SessionSnapshot,
        model_for_gw: &str,
        turn_index: u64,
        has_user_content: bool,
        outcome: &mut ContextAssemblyOutcome,
        timestamp_ms: u64,
    ) -> Result<Option<String>, SomaError> {
        let mut all_segs = outcome.plan.stable_prefix_segments.clone();
        all_segs.extend(outcome.plan.dynamic_suffix_segments.clone());
        let live_cut_policy = LiveCutPolicy::default();
        let bp_policy = CacheBreakpointPolicy::default();
        let phase = if has_user_content {
            CutPhase::TurnEnd
        } else {
            CutPhase::MidTurn
        };
        let step_index = active.ledger.records().len() as u64 + 1;
        let effective_est = outcome.effective_input_tokens;
        let cut_req = CompactionRequest {
            session_id: snap.session_id.clone(),
            session_mode: snap.mode,
            model_id: model_for_gw.to_string(),
            provider_id: snap.provider_id.clone(),
            turn_index,
            segments: all_segs,
            active_tools: outcome.plan.active_tools.clone(),
            confirmed_watermark: snap.confirmed_watermark.clone(),
            capabilities: None,
            previous_plan_id: active.last_plan_id,
            calibrated_tokens_override: Some(effective_est),
            dehydrate_on_checkpoint: false,
        };
        let cut_outcome = compact_prompt_with_shadow(
            &cut_req,
            &live_cut_policy,
            &bp_policy,
            phase,
            step_index,
            &mut active.cut_state,
            active.shadow.as_ref(),
            timestamp_ms,
        )
        .map_err(|err| SomaError::Context(err.to_string()))?;

        if cut_outcome.report.folded_segment_count > 0 {
            active
                .calibrator
                .invalidate(CalibrationInvalidationReason::Compaction);
            let saved = cut_outcome
                .report
                .estimated_tokens_before
                .saturating_sub(cut_outcome.report.estimated_tokens_after);
            let rewrite_tokens = if cut_outcome.report.prefix_preserved {
                0
            } else {
                cut_outcome.report.estimated_tokens_after
            };
            let seq = active.spine_log.records().len() as u64 + 1;
            active.spine_log.append(SpineDecisionRecord {
                seq,
                session_id: snap.session_id.clone(),
                timestamp_ms,
                turn_index,
                kind: SpineDecisionKind::LocalCut,
                estimated_tokens_before: cut_outcome.report.estimated_tokens_before,
                estimated_tokens_after: cut_outcome.report.estimated_tokens_after,
                estimated_saved_tokens: saved,
                estimated_rewrite_tokens: rewrite_tokens,
                shadow_ref: None,
                reason: format!(
                    "local cut folded {} segments",
                    cut_outcome.report.folded_segment_count
                ),
            })?;
            active.cut_usage.record_cut_event(
                format!("cut-t{turn_index}-s{step_index}"),
                turn_index,
                saved,
                rewrite_tokens,
            );
        } else if let Some(ref skip_reason) = cut_outcome.report.skip_reason {
            let seq = active.spine_log.records().len() as u64 + 1;
            active.spine_log.append(SpineDecisionRecord {
                seq,
                session_id: snap.session_id.clone(),
                timestamp_ms,
                turn_index,
                kind: SpineDecisionKind::LocalCutSkipped,
                estimated_tokens_before: cut_outcome.report.estimated_tokens_before,
                estimated_tokens_after: cut_outcome.report.estimated_tokens_after,
                estimated_saved_tokens: 0,
                estimated_rewrite_tokens: 0,
                shadow_ref: None,
                reason: skip_reason.clone(),
            })?;
        }
        outcome.plan = cut_outcome.plan;
        outcome.compaction_report = cut_outcome.report;
        outcome.summary_segment = cut_outcome.summary_segment;

        let mut out_segs = outcome.plan.stable_prefix_segments.clone();
        out_segs.extend(outcome.plan.dynamic_suffix_segments.clone());
        if needs_hard_cap_fallback_with_estimate(&out_segs, &live_cut_policy, Some(effective_est))
            && let Some(ref vault) = active.shadow
        {
            let foldable = select_foldable_segments(&out_segs);
            if !foldable.is_empty() {
                let tokens_before =
                    estimate_tokens(&out_segs, live_cut_policy.chars_per_token_estimate);
                let summarizer = DeterministicLocalSummarizer;
                if let Ok(fold) = execute_stage_fold(
                    vault,
                    &snap.session_id,
                    turn_index,
                    &format!("hard-cap-fallback-t{turn_index}"),
                    foldable,
                    None,
                    &summarizer,
                    live_cut_policy.max_summary_bytes,
                    timestamp_ms,
                ) {
                    let replaced: HashSet<&str> = fold
                        .replaced_segment_ids
                        .iter()
                        .map(String::as_str)
                        .collect();
                    outcome
                        .plan
                        .stable_prefix_segments
                        .retain(|s| !replaced.contains(s.segment_id.as_str()));
                    outcome
                        .plan
                        .dynamic_suffix_segments
                        .retain(|s| !replaced.contains(s.segment_id.as_str()));
                    outcome
                        .plan
                        .dynamic_suffix_segments
                        .insert(0, fold.summary_segment.clone());
                    out_segs = outcome.plan.stable_prefix_segments.clone();
                    out_segs.extend(outcome.plan.dynamic_suffix_segments.clone());
                    let tokens_after =
                        estimate_tokens(&out_segs, live_cut_policy.chars_per_token_estimate);
                    let saved = tokens_before.saturating_sub(tokens_after);
                    active.ledger.append_event(
                        timestamp_ms,
                        RolloutEvent::ContextFolded {
                            turn_index,
                            fold_id: fold.fold_id.clone(),
                            replaced_segment_ids: fold.replaced_segment_ids.clone(),
                            summary_segment: fold.summary_segment.clone(),
                        },
                    )?;
                    let seq = active.spine_log.records().len() as u64 + 1;
                    active.spine_log.append(SpineDecisionRecord {
                        seq,
                        session_id: snap.session_id.clone(),
                        timestamp_ms,
                        turn_index,
                        kind: SpineDecisionKind::HardCapFallback,
                        estimated_tokens_before: tokens_before,
                        estimated_tokens_after: tokens_after,
                        estimated_saved_tokens: saved,
                        estimated_rewrite_tokens: tokens_after,
                        shadow_ref: Some(fold.shadow_ref.clone()),
                        reason: format!(
                            "hard-cap fallback folded {} segments (fold_id={})",
                            fold.replaced_segment_ids.len(),
                            fold.fold_id
                        ),
                    })?;
                    active
                        .calibrator
                        .invalidate(CalibrationInvalidationReason::Compaction);
                    active.trajectory_events.push(TrajectoryOutcomeEvent {
                        event_id: format!(
                            "hard-cap:{}:t{turn_index}:{}",
                            snap.session_id, fold.fold_id
                        ),
                        session_id: snap.session_id.clone(),
                        turn_index,
                        timestamp_ms,
                        kind: TrajectoryEventKind::CompactionFallback,
                        tool_name: Some("compact_context".to_string()),
                        error_code: "hard_cap_fallback".to_string(),
                        error_signature: format!(
                            "hard-cap fallback folded {} segments",
                            fold.replaced_segment_ids.len()
                        ),
                        resolution_hint: Some(
                            "run compact_context earlier before hitting context hard cap"
                                .to_string(),
                        ),
                        source_trust_tier: TrustTier::Agent,
                        evidence_ref: format!("session:{}/fold:{}", snap.session_id, fold.fold_id),
                        tags: vec!["compaction_fallback".to_string()],
                    });
                    active.cut_usage.record_cut_event(
                        fold.fold_id,
                        turn_index,
                        saved,
                        tokens_after,
                    );
                }
            }
        }

        if has_user_content {
            let mut all_segments = outcome.plan.stable_prefix_segments.clone();
            all_segments.extend(outcome.plan.dynamic_suffix_segments.clone());
            active.ledger.append_event(
                timestamp_ms,
                RolloutEvent::TurnAppended {
                    turn_index,
                    segments: all_segments,
                },
            )?;
        }
        Ok(maybe_build_stage_fold_notice_with_estimate(
            &out_segs,
            &live_cut_policy,
            Some(effective_est),
        ))
    }

    pub(super) fn exec_context_recall(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        let Some(shadow) = active.shadow.as_ref() else {
            return Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some("shadow vault is unavailable for this session".to_string()),
                duration_ms: 0,
                sandbox_probe: None,
            });
        };

        let action = args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("find");
        match action {
            "find" => {
                let query = args
                    .get("query")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let case_sensitive = args
                    .get("case_sensitive")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let max_hits = args
                    .get("max_hits")
                    .and_then(serde_json::Value::as_u64)
                    .map_or(20, |v| (v as usize).clamp(1, 200));
                match shadow.find(query, case_sensitive, max_hits, 5) {
                    Ok(hits) => {
                        let preview = serde_json::to_string_pretty(&hits)
                            .unwrap_or_else(|_| "[]".to_string());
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
                    Err(err) => Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: 0,
                        sandbox_probe: None,
                    }),
                }
            }
            "read" => {
                let target = args
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let start_line = args
                    .get("start_line")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| v as usize);
                let end_line = args
                    .get("end_line")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| v as usize);
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(serde_json::Value::as_u64)
                    .map_or(16_384, |v| (v as usize).clamp(256, 65_536));
                match shadow.read(target, start_line, end_line, max_bytes) {
                    Ok(content) => Ok(ToolExecutionOutput {
                        ok: true,
                        output_preview: content,
                        offloaded_handle: None,
                        unified_diff: None,
                        error: None,
                        duration_ms: 0,
                        sandbox_probe: None,
                    }),
                    Err(err) => Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: 0,
                        sandbox_probe: None,
                    }),
                }
            }
            other => Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some(format!("unsupported context_recall action: {other}")),
                duration_ms: 0,
                sandbox_probe: None,
            }),
        }
    }

    pub(super) fn exec_compact_context(
        &self,
        session_id: &str,
        args: &serde_json::Value,
        timestamp_ms: u64,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let title = args
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(String::from);
        let summary = args
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .map(String::from);
        match self.compact_session(
            session_id,
            CompactSessionRequest {
                title,
                summary,
                timestamp_ms,
            },
        ) {
            Ok(resp) => {
                let preview = serde_json::to_string_pretty(&resp)
                    .unwrap_or_else(|_| resp.summary_preview.clone());
                Ok(ToolExecutionOutput {
                    ok: resp.ok,
                    output_preview: preview,
                    offloaded_handle: None,
                    unified_diff: None,
                    error: if resp.ok {
                        None
                    } else {
                        Some(resp.summary_preview)
                    },
                    duration_ms: 0,
                    sandbox_probe: None,
                })
            }
            Err(err) => Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some(err.to_string()),
                duration_ms: 0,
                sandbox_probe: None,
            }),
        }
    }
}

pub(super) fn fragment_to_canonical_segment(frag: AttributedFragment) -> CanonicalSegment {
    let mut seg = CanonicalSegment::new(
        frag.id,
        frag.kind,
        frag.trust_tier,
        matches!(frag.kind, SegmentKind::System | SegmentKind::Developer),
        frag.content,
        frag.attachments,
    );
    if !frag.tool_calls.is_empty() {
        seg = seg.with_tool_calls(frag.tool_calls);
    }
    if let (Some(call_id), Some(tool_name)) = (frag.tool_call_id, frag.tool_name) {
        seg = seg.with_tool_output_meta(call_id, tool_name);
    }
    seg
}

pub(super) fn select_foldable_segments(segments: &[CanonicalSegment]) -> &[CanonicalSegment] {
    let start = segments
        .iter()
        .take_while(|seg| matches!(seg.kind, SegmentKind::System | SegmentKind::Developer))
        .count();
    let tail_protected = segments.len().saturating_sub(4);
    let end = match segments
        .iter()
        .rposition(|seg| seg.kind == SegmentKind::UserMessage)
    {
        Some(last_user_idx) => tail_protected.min(last_user_idx),
        None => tail_protected,
    };
    if end <= start {
        &[]
    } else {
        &segments[start..end]
    }
}
