use axon_cache::{
    CacheBreakpointPolicy, CacheError, canonicalize_segment, compute_prefix_fingerprint,
    diff_prefix_stability, plan_cache_breakpoints, verify_segment_integrity,
    verify_watermark_continuity,
};
use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, PromptPlan, ProviderCapabilities, ToolSchema,
};
use axon_session::{SessionSnapshot, is_valid_sha256_hex};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::planner::{
    build_atomic_units, build_spine_checkpoint_segment, build_summary_segment,
    compute_hot_zone_right_ceiling, compute_protected_prefix_end, compute_shadow_left_floor,
    dehydrate_historical_tool_images, estimate_tokens, select_cuttable_range,
    snap_left_floor_to_unit_boundary, snap_right_ceiling_to_unit_boundary,
};
use crate::policy::{
    CompactionOutcome, CompactionReport, CompactionRequest, CutPhase, CutRuntimeState,
    LiveCutError, LiveCutPolicy,
};
use crate::shadow::{ShadowKind, ShadowVault};
use crate::stage_fold::build_archive_and_catalog;

pub fn compact_prompt(
    req: &CompactionRequest,
    policy: &LiveCutPolicy,
    breakpoint_policy: &CacheBreakpointPolicy,
) -> Result<CompactionOutcome, LiveCutError> {
    policy.validate()?;
    validate_request_metadata(req)?;

    let canonical = canonicalize_and_verify(&req.segments)?;
    if let Some(wm) = &req.confirmed_watermark {
        validate_watermark(wm, &canonical)?;
    }

    let estimated_tokens_before = req
        .calibrated_tokens_override
        .unwrap_or_else(|| estimate_tokens(&canonical, policy.chars_per_token_estimate));
    let triggered = estimated_tokens_before > policy.trigger_total_tokens;
    let protected_prefix_end = compute_protected_prefix_end(&canonical, req, policy);
    let tail_start = canonical
        .len()
        .saturating_sub(policy.preserve_recent_tail_segments)
        .max(protected_prefix_end);
    let preserved_tail_segments = canonical.len() - tail_start;

    let (output_segments, summary_segment, folded_segment_count, estimated_rewrite_tokens) =
        if triggered && tail_start > protected_prefix_end {
            let folded = &canonical[protected_prefix_end..tail_start];
            let summary = build_summary_segment(req.turn_index, folded, policy.max_summary_bytes);
            let mut merged = Vec::with_capacity(protected_prefix_end + 1 + preserved_tail_segments);
            merged.extend_from_slice(&canonical[..protected_prefix_end]);
            merged.push(summary.clone());
            merged.extend_from_slice(&canonical[tail_start..]);
            let rewrite_tokens = estimate_tokens(
                &merged[protected_prefix_end..],
                policy.chars_per_token_estimate,
            );
            (merged, Some(summary), folded.len(), rewrite_tokens)
        } else {
            (canonical.clone(), None, 0, 0)
        };

    let estimated_tokens_after = if folded_segment_count == 0 {
        estimated_tokens_before
    } else {
        estimate_tokens(&output_segments, policy.chars_per_token_estimate)
    };
    let estimated_saved_tokens = if folded_segment_count > 0 {
        estimated_tokens_before.saturating_sub(estimated_tokens_after)
    } else {
        0
    };

    finalize_outcome(
        req,
        breakpoint_policy,
        &canonical,
        output_segments,
        summary_segment,
        FinalizeParams {
            triggered,
            folded_segment_count,
            estimated_tokens_before,
            estimated_tokens_after,
            protected_prefix_end,
            preserved_tail_segments,
            shadow_ref: None,
            estimated_saved_tokens,
            estimated_rewrite_tokens,
            skip_reason: None,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compact_prompt_with_shadow(
    req: &CompactionRequest,
    policy: &LiveCutPolicy,
    breakpoint_policy: &CacheBreakpointPolicy,
    phase: CutPhase,
    step_index: u64,
    state: &mut CutRuntimeState,
    vault: Option<&ShadowVault>,
    now_ms: u64,
) -> Result<CompactionOutcome, LiveCutError> {
    policy.validate()?;
    validate_request_metadata(req)?;

    let canonical = canonicalize_and_verify(&req.segments)?;
    if let Some(wm) = &req.confirmed_watermark {
        validate_watermark(wm, &canonical)?;
    }

    let estimated_tokens_before = req
        .calibrated_tokens_override
        .unwrap_or_else(|| estimate_tokens(&canonical, policy.chars_per_token_estimate));
    let trigger_threshold = match phase {
        CutPhase::MidTurn => policy.mid_turn_trigger_tokens,
        CutPhase::TurnEnd => policy.trigger_total_tokens,
    };
    let triggered = estimated_tokens_before > trigger_threshold;

    let mut canonical = canonical;
    let receipts = if req.dehydrate_on_checkpoint || estimated_tokens_before >= trigger_threshold {
        let floor = compute_protected_prefix_end(&canonical, req, policy);
        dehydrate_historical_tool_images(
            &mut canonical[floor..],
            policy.preserve_recent_tool_rounds,
            512,
        )
    } else {
        Vec::new()
    };
    let image_savings = receipts
        .iter()
        .map(|r| r.estimated_tokens_saved)
        .sum::<u64>();
    let mut outcome = compact_shadow_canonical(
        req,
        policy,
        breakpoint_policy,
        phase,
        step_index,
        state,
        vault,
        now_ms,
        canonical,
        triggered,
        estimated_tokens_before,
    )?;
    let report = &mut outcome.report;
    report.dehydrated_image_count = receipts.len();
    if req.calibrated_tokens_override.is_some() {
        let mut after = estimated_tokens_before.saturating_sub(image_savings);
        if report.folded_segment_count > 0 {
            after = after.saturating_sub(report.estimated_saved_tokens);
        }
        report.estimated_tokens_after = after;
    } else if !receipts.is_empty() && report.folded_segment_count == 0 {
        let plan = &outcome.plan;
        let segments = [
            &plan.stable_prefix_segments[..],
            &plan.dynamic_suffix_segments[..],
        ]
        .concat();
        report.estimated_tokens_after = estimate_tokens(&segments, policy.chars_per_token_estimate);
    }
    if !receipts.is_empty() {
        report.estimated_saved_tokens =
            estimated_tokens_before.saturating_sub(report.estimated_tokens_after);
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn compact_shadow_canonical(
    req: &CompactionRequest,
    policy: &LiveCutPolicy,
    breakpoint_policy: &CacheBreakpointPolicy,
    phase: CutPhase,
    step_index: u64,
    state: &mut CutRuntimeState,
    vault: Option<&ShadowVault>,
    now_ms: u64,
    canonical: Vec<CanonicalSegment>,
    triggered: bool,
    estimated_tokens_before: u64,
) -> Result<CompactionOutcome, LiveCutError> {
    let units = build_atomic_units(&canonical);

    let raw_left_floor = compute_shadow_left_floor(&canonical, req, policy);
    let left_floor = snap_left_floor_to_unit_boundary(raw_left_floor, &units, canonical.len());

    let raw_right_ceiling = compute_hot_zone_right_ceiling(&canonical, &units, policy);
    let right_ceiling =
        snap_right_ceiling_to_unit_boundary(raw_right_ceiling, &units).max(left_floor);
    let preserved_tail_segments = canonical.len().saturating_sub(right_ceiling);

    if !triggered {
        return finalize_outcome(
            req,
            breakpoint_policy,
            &canonical,
            canonical.clone(),
            None,
            FinalizeParams {
                triggered: false,
                folded_segment_count: 0,
                estimated_tokens_before,
                estimated_tokens_after: estimated_tokens_before,
                protected_prefix_end: left_floor,
                preserved_tail_segments,
                shadow_ref: None,
                estimated_saved_tokens: 0,
                estimated_rewrite_tokens: 0,
                skip_reason: None,
            },
        );
    }

    let (cut_range, excluded_due_to_failure) =
        select_cuttable_range(&canonical, &units, left_floor, right_ceiling, policy);

    let Some((cut_start, cut_end)) = cut_range else {
        let skip_reason = if excluded_due_to_failure {
            Some("failed_tool_protected".to_string())
        } else {
            Some("no_cuttable_segments".to_string())
        };
        return finalize_outcome(
            req,
            breakpoint_policy,
            &canonical,
            canonical.clone(),
            None,
            FinalizeParams {
                triggered: true,
                folded_segment_count: 0,
                estimated_tokens_before,
                estimated_tokens_after: estimated_tokens_before,
                protected_prefix_end: left_floor,
                preserved_tail_segments,
                shadow_ref: None,
                estimated_saved_tokens: 0,
                estimated_rewrite_tokens: 0,
                skip_reason,
            },
        );
    };

    let folded = &canonical[cut_start..cut_end];
    let next_cut_num = state.cut_counter.saturating_add(1);
    let cut_id = format!("t{}-c{next_cut_num}", req.turn_index);
    let expected_shadow_ref = format!("cut:{cut_id}");

    let candidate_summary = build_spine_checkpoint_segment(
        &cut_id,
        &expected_shadow_ref,
        req.turn_index,
        folded,
        policy.max_summary_bytes,
    );

    let folded_tokens = estimate_tokens(folded, policy.chars_per_token_estimate);
    let summary_tokens = estimate_tokens(
        std::slice::from_ref(&candidate_summary),
        policy.chars_per_token_estimate,
    );
    let suffix_tokens = estimate_tokens(&canonical[cut_end..], policy.chars_per_token_estimate);
    let estimated_saved_tokens = folded_tokens.saturating_sub(summary_tokens);
    let estimated_rewrite_tokens = summary_tokens.saturating_add(suffix_tokens);

    if phase == CutPhase::MidTurn {
        let skip_reason = if let Some(last_step) = state.last_cut_step
            && step_index.saturating_sub(last_step) < policy.mid_turn_cooldown_steps
        {
            Some("mid_turn_cooldown")
        } else if estimated_saved_tokens < policy.min_net_savings_tokens {
            Some("insufficient_net_savings")
        } else if state
            .turn_rewrite_tokens
            .saturating_add(estimated_rewrite_tokens)
            > policy.max_mid_turn_rewrite_budget_tokens
        {
            Some("mid_turn_rewrite_budget_exceeded")
        } else if estimated_saved_tokens.saturating_mul(policy.expected_remaining_steps)
            <= estimated_rewrite_tokens
        {
            Some("mid_turn_cache_economics_negative")
        } else {
            None
        };
        if let Some(reason) = skip_reason {
            return finalize_outcome(
                req,
                breakpoint_policy,
                &canonical,
                canonical.clone(),
                None,
                FinalizeParams {
                    triggered: true,
                    folded_segment_count: 0,
                    estimated_tokens_before,
                    estimated_tokens_after: estimated_tokens_before,
                    protected_prefix_end: left_floor,
                    preserved_tail_segments,
                    shadow_ref: None,
                    estimated_saved_tokens,
                    estimated_rewrite_tokens,
                    skip_reason: Some(reason.to_string()),
                },
            );
        }
    }

    // Fail-Closed Shadow backup (`cut:<cut_id>`) before replacing.
    let (archive_content, catalog) = build_archive_and_catalog(folded);
    let title = format!("local-cut:{cut_id}:turn-{}", req.turn_index);
    let shadow_ref = match vault.and_then(|v| {
        v.put(
            ShadowKind::Cut,
            &cut_id,
            title,
            &archive_content,
            catalog,
            now_ms,
        )
        .ok()
    }) {
        Some(ref_id) => ref_id,
        None => {
            return finalize_outcome(
                req,
                breakpoint_policy,
                &canonical,
                canonical.clone(),
                None,
                FinalizeParams {
                    triggered: true,
                    folded_segment_count: 0,
                    estimated_tokens_before,
                    estimated_tokens_after: estimated_tokens_before,
                    protected_prefix_end: left_floor,
                    preserved_tail_segments,
                    shadow_ref: None,
                    estimated_saved_tokens,
                    estimated_rewrite_tokens,
                    skip_reason: Some("shadow_backup_failed_fail_closed".to_string()),
                },
            );
        }
    };

    state.cut_counter = next_cut_num;
    state.last_cut_step = Some(step_index);
    if phase == CutPhase::MidTurn {
        state.turn_rewrite_tokens = state
            .turn_rewrite_tokens
            .saturating_add(estimated_rewrite_tokens);
    }

    let summary_segment = if shadow_ref == expected_shadow_ref {
        candidate_summary
    } else {
        build_spine_checkpoint_segment(
            &cut_id,
            &shadow_ref,
            req.turn_index,
            folded,
            policy.max_summary_bytes,
        )
    };

    let mut merged = Vec::with_capacity(cut_start + 1 + canonical.len().saturating_sub(cut_end));
    merged.extend_from_slice(&canonical[..cut_start]);
    merged.push(summary_segment.clone());
    merged.extend_from_slice(&canonical[cut_end..]);

    let estimated_tokens_after = estimate_tokens(&merged, policy.chars_per_token_estimate);
    let actual_preserved_tail = canonical.len().saturating_sub(cut_end);

    finalize_outcome(
        req,
        breakpoint_policy,
        &canonical,
        merged,
        Some(summary_segment),
        FinalizeParams {
            triggered: true,
            folded_segment_count: folded.len(),
            estimated_tokens_before,
            estimated_tokens_after,
            protected_prefix_end: cut_start,
            preserved_tail_segments: actual_preserved_tail,
            shadow_ref: Some(shadow_ref),
            estimated_saved_tokens,
            estimated_rewrite_tokens,
            skip_reason: None,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compact_from_snapshot(
    snapshot: &SessionSnapshot,
    segments: Vec<CanonicalSegment>,
    active_tools: Vec<ToolSchema>,
    capabilities: Option<ProviderCapabilities>,
    previous_plan_id: Option<Uuid>,
    turn_index: u64,
    policy: &LiveCutPolicy,
    breakpoint_policy: &CacheBreakpointPolicy,
) -> Result<CompactionOutcome, LiveCutError> {
    let req = CompactionRequest {
        session_id: snapshot.session_id.clone(),
        session_mode: snapshot.mode,
        model_id: snapshot.model_id.clone(),
        provider_id: snapshot.provider_id.clone(),
        turn_index,
        segments,
        active_tools,
        confirmed_watermark: snapshot.confirmed_watermark.clone(),
        capabilities,
        previous_plan_id,
        calibrated_tokens_override: None,
        dehydrate_on_checkpoint: false,
    };
    compact_prompt(&req, policy, breakpoint_policy)
}

struct FinalizeParams {
    triggered: bool,
    folded_segment_count: usize,
    estimated_tokens_before: u64,
    estimated_tokens_after: u64,
    protected_prefix_end: usize,
    preserved_tail_segments: usize,
    shadow_ref: Option<String>,
    estimated_saved_tokens: u64,
    estimated_rewrite_tokens: u64,
    skip_reason: Option<String>,
}

fn finalize_outcome(
    req: &CompactionRequest,
    breakpoint_policy: &CacheBreakpointPolicy,
    canonical: &[CanonicalSegment],
    output_segments: Vec<CanonicalSegment>,
    summary_segment: Option<CanonicalSegment>,
    params: FinalizeParams,
) -> Result<CompactionOutcome, LiveCutError> {
    let prefix_stability = diff_prefix_stability(canonical, &output_segments);
    let breakpoint_plan = plan_cache_breakpoints(
        &output_segments,
        breakpoint_policy,
        req.capabilities.as_ref(),
    )?;
    let stable_count = output_segments.iter().take_while(|s| s.cacheable).count();
    let stable_prefix_segments = output_segments[..stable_count].to_vec();
    let dynamic_suffix_segments = output_segments[stable_count..].to_vec();
    let prefix_fp = compute_prefix_fingerprint(&stable_prefix_segments);
    let full_fp = compute_prefix_fingerprint(&output_segments);
    let (plan_id, plan_fingerprint) =
        compute_plan_identity(req, &prefix_fp.prefix_sha256, &full_fp.prefix_sha256)?;

    let required_prefix = req
        .confirmed_watermark
        .as_ref()
        .map_or(params.protected_prefix_end, |wm| {
            wm.confirmed_segment_count.max(params.protected_prefix_end)
        });
    let prefix_preserved = prefix_stability.shared_prefix_segments >= required_prefix;

    let plan = PromptPlan {
        plan_id,
        session_id: req.session_id.clone(),
        session_mode: req.session_mode,
        model_id: req.model_id.clone(),
        provider_id: req.provider_id.clone(),
        stable_prefix_segments,
        dynamic_suffix_segments,
        active_tools: req.active_tools.clone(),
        prefix_bytes: prefix_fp.prefix_bytes,
        prefix_sha256: prefix_fp.prefix_sha256,
        plan_fingerprint,
        compile_duration_us: 0,
        reused_from_plan_id: if prefix_preserved {
            req.previous_plan_id
        } else {
            None
        },
    };

    let report = CompactionReport {
        dehydrated_image_count: 0,
        triggered: params.triggered,
        segments_before: canonical.len(),
        segments_after: output_segments.len(),
        folded_segment_count: params.folded_segment_count,
        estimated_tokens_before: params.estimated_tokens_before,
        estimated_tokens_after: params.estimated_tokens_after,
        protected_prefix_segments: params.protected_prefix_end,
        preserved_tail_segments: params.preserved_tail_segments,
        prefix_preserved,
        prefix_stability,
        breakpoint_plan,
        shadow_ref: params.shadow_ref,
        estimated_saved_tokens: params.estimated_saved_tokens,
        estimated_rewrite_tokens: params.estimated_rewrite_tokens,
        skip_reason: params.skip_reason,
    };

    Ok(CompactionOutcome {
        plan,
        summary_segment,
        report,
    })
}

fn validate_request_metadata(req: &CompactionRequest) -> Result<(), LiveCutError> {
    for (label, value) in [
        ("session_id", req.session_id.as_str()),
        ("model_id", req.model_id.as_str()),
        ("provider_id", req.provider_id.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(LiveCutError::InvalidRequest(format!(
                "{label} must not be empty"
            )));
        }
    }
    for tool in &req.active_tools {
        tool.validate()?;
    }
    Ok(())
}

fn canonicalize_and_verify(
    segments: &[CanonicalSegment],
) -> Result<Vec<CanonicalSegment>, LiveCutError> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        let canon = canonicalize_segment(seg);
        verify_segment_integrity(&canon)?;
        out.push(canon);
    }
    Ok(out)
}

fn validate_watermark(
    wm: &ConfirmedWatermark,
    canonical: &[CanonicalSegment],
) -> Result<(), LiveCutError> {
    if !is_valid_sha256_hex(&wm.prefix_sha256) {
        return Err(LiveCutError::WatermarkViolation {
            turn_index: wm.turn_index,
            reason: format!("invalid watermark SHA-256 digest: {}", wm.prefix_sha256),
        });
    }
    verify_watermark_continuity(wm, canonical).map_err(|err| {
        let reason = match err {
            CacheError::WatermarkContinuityMismatch { reason, .. } => reason,
            other => other.to_string(),
        };
        LiveCutError::WatermarkViolation {
            turn_index: wm.turn_index,
            reason,
        }
    })?;
    Ok(())
}

fn frame_bytes(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn compute_plan_identity(
    req: &CompactionRequest,
    prefix_sha256: &str,
    full_sha256: &str,
) -> Result<(Uuid, String), LiveCutError> {
    let mode_bytes = serde_json::to_vec(&req.session_mode)
        .map_err(|err| LiveCutError::InvalidRequest(err.to_string()))?;
    let tools_bytes = serde_json::to_vec(&req.active_tools)
        .map_err(|err| LiveCutError::InvalidRequest(err.to_string()))?;

    let mut hash = Sha256::new();
    hash.update(b"axon-live-cut/plan/v1\0");
    frame_bytes(&mut hash, req.session_id.as_bytes());
    frame_bytes(&mut hash, &mode_bytes);
    frame_bytes(&mut hash, req.model_id.as_bytes());
    frame_bytes(&mut hash, req.provider_id.as_bytes());
    hash.update(req.turn_index.to_be_bytes());
    frame_bytes(&mut hash, prefix_sha256.as_bytes());
    frame_bytes(&mut hash, full_sha256.as_bytes());
    frame_bytes(&mut hash, &tools_bytes);

    let digest = hash.finalize();
    let mut id_bytes = [0u8; 16];
    id_bytes.copy_from_slice(&digest[..16]);
    Ok((Uuid::from_bytes(id_bytes), format!("{digest:x}")))
}
