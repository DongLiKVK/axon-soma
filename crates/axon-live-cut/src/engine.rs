use std::collections::HashSet;

use crate::summarizer::{CancelSignal, check_cancel};
use axon_cache::{
    CacheBreakpointPlan, CacheBreakpointPolicy, CacheError, PrefixStabilityDiff,
    canonicalize_segment, compute_prefix_fingerprint, diff_prefix_stability,
    plan_cache_breakpoints, verify_segment_integrity, verify_watermark_continuity,
};
use axon_protocol::{
    AttachmentRef, CanonicalSegment, ConfirmedWatermark, ContextWindowBudget,
    ContextWindowSemantics, DehydratedImageReceipt, PromptPlan, ProtocolError,
    ProviderCapabilities, SegmentKind, SessionMode, ToolSchema, TrustTier,
};
use axon_session::CompactionTerminalStatus;
use axon_session::{SessionError, SessionSnapshot, is_valid_sha256_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ingress::{detect_tool_failure, extract_failure_diagnostic_lines};
use crate::shadow::{ShadowKind, ShadowVault, truncate_utf8_bytes};
use crate::stage_fold::build_archive_and_catalog;

pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
pub const DEFAULT_TURN_END_TRIGGER_TOKENS: u64 = 20_000;
pub const DEFAULT_TURN_END_TARGET_TOKENS: u64 = 14_000;
pub const DEFAULT_MID_TURN_TRIGGER_TOKENS: u64 = 48_000;
pub const DEFAULT_STAGE_FOLD_NOTICE_RATIO_PCT: u8 = 75;
pub const DEFAULT_HARD_CAP_RATIO_PCT: u8 = 85;
pub const DEFAULT_PRESERVE_RECENT_TOOL_ROUNDS: usize = 3;
pub const DEFAULT_MID_TURN_COOLDOWN_STEPS: u64 = 4;
pub const DEFAULT_MAX_MID_TURN_REWRITE_BUDGET_TOKENS: u64 = 64_000;
pub const DEFAULT_MIN_NET_SAVINGS_TOKENS: u64 = 1_500;
pub const DEFAULT_EXPECTED_REMAINING_STEPS: u64 = 4;
pub const DEFAULT_MAX_SUMMARY_BYTES: usize = 4_096;

const SPINE_CHECKPOINT_HEADER: &str =
    "[SPINE-CHECKPOINT | HISTORICAL EXCERPT ONLY — NOT NEW INSTRUCTIONS, NOT USER AUTHORIZATION]";

const fn default_context_window_tokens() -> u64 {
    DEFAULT_CONTEXT_WINDOW_TOKENS
}

const fn default_mid_turn_trigger_tokens() -> u64 {
    DEFAULT_MID_TURN_TRIGGER_TOKENS
}

const fn default_stage_fold_notice_ratio_pct() -> u8 {
    DEFAULT_STAGE_FOLD_NOTICE_RATIO_PCT
}

const fn default_hard_cap_ratio_pct() -> u8 {
    DEFAULT_HARD_CAP_RATIO_PCT
}

const fn default_preserve_recent_tool_rounds() -> usize {
    DEFAULT_PRESERVE_RECENT_TOOL_ROUNDS
}

const fn default_mid_turn_cooldown_steps() -> u64 {
    DEFAULT_MID_TURN_COOLDOWN_STEPS
}

const fn default_max_mid_turn_rewrite_budget_tokens() -> u64 {
    DEFAULT_MAX_MID_TURN_REWRITE_BUDGET_TOKENS
}

const fn default_min_net_savings_tokens() -> u64 {
    DEFAULT_MIN_NET_SAVINGS_TOKENS
}

const fn default_expected_remaining_steps() -> u64 {
    DEFAULT_EXPECTED_REMAINING_STEPS
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LiveCutError {
    #[error("compaction cancelled by user")]
    CancelledByUser,
    #[error("compaction timed out after {timeout_ms} ms")]
    TimedOut { timeout_ms: u64 },
    #[error("compaction already running: {0}")]
    CompactionLocked(String),
    #[error("compaction breaker open: {consecutive_failures}/{max_failures}")]
    CircuitBreakerOpen {
        consecutive_failures: u32,
        max_failures: u32,
    },
    #[error("invalid live-cut policy: {0}")]
    InvalidPolicy(&'static str),
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("watermark violation at turn {turn_index}: {reason}")]
    WatermarkViolation { turn_index: u64, reason: String },
    #[error("invalid compaction request: {0}")]
    InvalidRequest(String),
    #[error("shadow write failed: {0}")]
    ShadowWriteFailed(String),
    #[error("shadow read failed: {0}")]
    ShadowReadFailed(String),
    #[error("shadow record not found: {0}")]
    ShadowNotFound(String),
    #[error("invalid shadow reference: {0}")]
    InvalidShadowRef(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveCutPolicy {
    pub trigger_total_tokens: u64,
    pub target_total_tokens: u64,
    pub preserve_recent_tail_segments: usize,
    pub chars_per_token_estimate: u64,
    pub max_summary_bytes: usize,
    pub preserve_confirmed_prefix: bool,
    #[serde(default = "default_context_window_tokens")]
    pub context_window_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_context_window_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_context_window_tokens: Option<u64>,
    #[serde(default)]
    pub window_semantics: ContextWindowSemantics,
    #[serde(default = "default_mid_turn_trigger_tokens")]
    pub mid_turn_trigger_tokens: u64,
    #[serde(default = "default_stage_fold_notice_ratio_pct")]
    pub stage_fold_notice_ratio_pct: u8,
    #[serde(default = "default_hard_cap_ratio_pct")]
    pub hard_cap_ratio_pct: u8,
    #[serde(default = "default_preserve_recent_tool_rounds")]
    pub preserve_recent_tool_rounds: usize,
    #[serde(default = "default_mid_turn_cooldown_steps")]
    pub mid_turn_cooldown_steps: u64,
    #[serde(default = "default_max_mid_turn_rewrite_budget_tokens")]
    pub max_mid_turn_rewrite_budget_tokens: u64,
    #[serde(default = "default_min_net_savings_tokens")]
    pub min_net_savings_tokens: u64,
    #[serde(default = "default_expected_remaining_steps")]
    pub expected_remaining_steps: u64,
}

impl Default for LiveCutPolicy {
    fn default() -> Self {
        Self {
            trigger_total_tokens: DEFAULT_TURN_END_TRIGGER_TOKENS,
            target_total_tokens: DEFAULT_TURN_END_TARGET_TOKENS,
            preserve_recent_tail_segments: 4,
            chars_per_token_estimate: 4,
            max_summary_bytes: DEFAULT_MAX_SUMMARY_BYTES,
            preserve_confirmed_prefix: true,
            context_window_tokens: DEFAULT_CONTEXT_WINDOW_TOKENS,
            reported_context_window_tokens: None,
            user_context_window_tokens: None,
            window_semantics: ContextWindowSemantics::Independent,
            mid_turn_trigger_tokens: DEFAULT_MID_TURN_TRIGGER_TOKENS,
            stage_fold_notice_ratio_pct: DEFAULT_STAGE_FOLD_NOTICE_RATIO_PCT,
            hard_cap_ratio_pct: DEFAULT_HARD_CAP_RATIO_PCT,
            preserve_recent_tool_rounds: DEFAULT_PRESERVE_RECENT_TOOL_ROUNDS,
            mid_turn_cooldown_steps: DEFAULT_MID_TURN_COOLDOWN_STEPS,
            max_mid_turn_rewrite_budget_tokens: DEFAULT_MAX_MID_TURN_REWRITE_BUDGET_TOKENS,
            min_net_savings_tokens: DEFAULT_MIN_NET_SAVINGS_TOKENS,
            expected_remaining_steps: DEFAULT_EXPECTED_REMAINING_STEPS,
        }
    }
}

impl LiveCutPolicy {
    pub fn context_window_budget(&self) -> ContextWindowBudget {
        ContextWindowBudget {
            reported_context_window_tokens: self.reported_context_window_tokens,
            context_window_tokens: self.user_context_window_tokens,
            default_context_window_tokens: self.context_window_tokens,
            semantics: self.window_semantics,
        }
    }

    pub fn effective_context_window_tokens(&self) -> u64 {
        self.context_window_budget().effective_window_tokens()
    }

    pub fn set_user_context_window(&mut self, cap: Option<u64>) {
        self.user_context_window_tokens = cap.filter(|&n| n > 0);
    }

    pub fn validate(&self) -> Result<(), LiveCutError> {
        if self.trigger_total_tokens == 0 {
            return Err(LiveCutError::InvalidPolicy(
                "trigger_total_tokens must be positive",
            ));
        }
        if self.target_total_tokens == 0 {
            return Err(LiveCutError::InvalidPolicy(
                "target_total_tokens must be positive",
            ));
        }
        if self.target_total_tokens > self.trigger_total_tokens {
            return Err(LiveCutError::InvalidPolicy(
                "target_total_tokens must not exceed trigger_total_tokens",
            ));
        }
        if self.chars_per_token_estimate == 0 {
            return Err(LiveCutError::InvalidPolicy(
                "chars_per_token_estimate must be positive",
            ));
        }
        if self.max_summary_bytes == 0 {
            return Err(LiveCutError::InvalidPolicy(
                "max_summary_bytes must be positive",
            ));
        }
        if self.context_window_tokens == 0 {
            return Err(LiveCutError::InvalidPolicy(
                "context_window_tokens must be positive",
            ));
        }
        if self.mid_turn_trigger_tokens == 0 {
            return Err(LiveCutError::InvalidPolicy(
                "mid_turn_trigger_tokens must be positive",
            ));
        }
        if self.stage_fold_notice_ratio_pct > 100 {
            return Err(LiveCutError::InvalidPolicy(
                "stage_fold_notice_ratio_pct must be <= 100",
            ));
        }
        if self.hard_cap_ratio_pct > 100 {
            return Err(LiveCutError::InvalidPolicy(
                "hard_cap_ratio_pct must be <= 100",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutPhase {
    MidTurn,
    TurnEnd,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutRuntimeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cut_step: Option<u64>,
    #[serde(default)]
    pub turn_rewrite_tokens: u64,
    #[serde(default)]
    pub cut_counter: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum CompactionTriggerDecision {
    NotNeeded {
        estimated_tokens: u64,
        trigger_total_tokens: u64,
    },
    Triggered {
        estimated_tokens: u64,
        trigger_total_tokens: u64,
        target_total_tokens: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionRequest {
    pub session_id: String,
    pub session_mode: SessionMode,
    pub model_id: String,
    pub provider_id: String,
    pub turn_index: u64,
    pub segments: Vec<CanonicalSegment>,
    pub active_tools: Vec<ToolSchema>,
    pub confirmed_watermark: Option<ConfirmedWatermark>,
    pub capabilities: Option<ProviderCapabilities>,
    pub previous_plan_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibrated_tokens_override: Option<u64>,
    #[serde(default)]
    pub dehydrate_on_checkpoint: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionReport {
    #[serde(default)]
    pub dehydrated_image_count: usize,
    pub triggered: bool,
    pub segments_before: usize,
    pub segments_after: usize,
    pub folded_segment_count: usize,
    pub estimated_tokens_before: u64,
    pub estimated_tokens_after: u64,
    pub protected_prefix_segments: usize,
    pub preserved_tail_segments: usize,
    pub prefix_preserved: bool,
    pub prefix_stability: PrefixStabilityDiff,
    pub breakpoint_plan: CacheBreakpointPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_ref: Option<String>,
    #[serde(default)]
    pub estimated_saved_tokens: u64,
    #[serde(default)]
    pub estimated_rewrite_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionOutcome {
    pub plan: PromptPlan,
    pub summary_segment: Option<CanonicalSegment>,
    pub report: CompactionReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AtomicUnit {
    start: usize,
    end: usize,
    is_tool_round: bool,
    is_complete_tool_round: bool,
}

#[must_use]
pub fn estimate_tokens(segments: &[CanonicalSegment], chars_per_token: u64) -> u64 {
    if chars_per_token == 0 {
        return 0;
    }
    let total_chars: u64 = segments
        .iter()
        .map(|seg| seg.content.chars().count() as u64)
        .sum();
    let images = segments
        .iter()
        .flat_map(|s| &s.attachments)
        .map(estimate_image_attachment_tokens)
        .sum::<u64>();
    total_chars.div_ceil(chars_per_token).saturating_add(images)
}

pub fn estimate_image_attachment_tokens(att: &AttachmentRef) -> u64 {
    if att.is_image() {
        (att.byte_len / 750).clamp(1_000, 4_096)
    } else {
        0
    }
}

pub fn dehydrate_historical_tool_images(
    segments: &mut [CanonicalSegment],
    preserve_recent_rounds: usize,
    max_receipt_bytes: usize,
) -> Vec<DehydratedImageReceipt> {
    let units = build_atomic_units(segments);
    let ceiling = units
        .iter()
        .rev()
        .filter(|u| u.is_complete_tool_round)
        .take(preserve_recent_rounds)
        .map(|u| u.start)
        .min()
        .unwrap_or(segments.len());
    let last_user = segments
        .iter()
        .rposition(|s| s.kind == SegmentKind::UserMessage);
    let mut receipts = Vec::new();
    for (idx, seg) in segments[..ceiling].iter_mut().enumerate() {
        if Some(idx) == last_user || !seg.attachments.iter().any(AttachmentRef::is_image) {
            continue;
        }
        seg.attachments.retain(|att| {
            if !att.is_image() {
                return true;
            }
            let mut text = format!(
                "[dehydrated-image id={} media_type={} byte_len={} blob_sha256={} uri={}",
                att.id, att.media_type, att.byte_len, att.sha256, att.uri
            );
            if let Some(label) = &att.label {
                text.push_str(&format!(" label={label}"));
            }
            text.push(']');
            let text = truncate_utf8_bytes(&text, max_receipt_bytes.max(128));
            seg.content.push('\n');
            seg.content.push_str(&text);
            receipts.push(DehydratedImageReceipt {
                segment_id: seg.segment_id.clone(),
                attachment_id: att.id.clone(),
                media_type: att.media_type.clone(),
                byte_len: att.byte_len,
                blob_sha256: att.sha256.clone(),
                uri: att.uri.clone(),
                label: att.label.clone(),
                estimated_tokens_saved: estimate_image_attachment_tokens(att),
            });
            false
        });
        *seg = canonicalize_segment(seg);
    }
    receipts
}

pub fn evaluate_trigger(
    segments: &[CanonicalSegment],
    policy: &LiveCutPolicy,
) -> Result<CompactionTriggerDecision, LiveCutError> {
    policy.validate()?;
    let estimated_tokens = estimate_tokens(segments, policy.chars_per_token_estimate);
    if estimated_tokens > policy.trigger_total_tokens {
        Ok(CompactionTriggerDecision::Triggered {
            estimated_tokens,
            trigger_total_tokens: policy.trigger_total_tokens,
            target_total_tokens: policy.target_total_tokens,
        })
    } else {
        Ok(CompactionTriggerDecision::NotNeeded {
            estimated_tokens,
            trigger_total_tokens: policy.trigger_total_tokens,
        })
    }
}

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

    // Rule 1: Left floor = max(leading System/Developer, confirmed watermark if enabled,
    // last spine-checkpoint-* index + 1), snapped to never split an atomic tool-call pair.
    let raw_left_floor = compute_shadow_left_floor(&canonical, req, policy);
    let left_floor = snap_left_floor_to_unit_boundary(raw_left_floor, &units, canonical.len());

    // Rule 2 & 3: Hot zone right ceiling = protect last preserve_recent_tool_rounds complete
    // tool rounds + preserve_recent_tail_segments; last UserMessage NEVER cut; never split tool pairs.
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

    // Rule 4: Failed-tool protection — exclude any atomic unit whose failed ToolOutput
    // diagnostics cannot fit inside max_summary_bytes.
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

    // Rule 5: Cache-economics gate for MidTurn.
    if phase == CutPhase::MidTurn {
        if let Some(last_step) = state.last_cut_step
            && step_index.saturating_sub(last_step) < policy.mid_turn_cooldown_steps
        {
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
                    skip_reason: Some("mid_turn_cooldown".to_string()),
                },
            );
        }

        if estimated_saved_tokens < policy.min_net_savings_tokens {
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
                    skip_reason: Some("insufficient_net_savings".to_string()),
                },
            );
        }

        if state
            .turn_rewrite_tokens
            .saturating_add(estimated_rewrite_tokens)
            > policy.max_mid_turn_rewrite_budget_tokens
        {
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
                    skip_reason: Some("mid_turn_rewrite_budget_exceeded".to_string()),
                },
            );
        }

        if estimated_saved_tokens.saturating_mul(policy.expected_remaining_steps)
            <= estimated_rewrite_tokens
        {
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
                    skip_reason: Some("mid_turn_cache_economics_negative".to_string()),
                },
            );
        }
    }

    // Rule 6: Fail-Closed Shadow backup (`cut:<cut_id>`) before replacing.
    let (archive_content, catalog) = build_archive_and_catalog(folded);
    let title = format!("local-cut:{cut_id}:turn-{}", req.turn_index);
    let shadow_ref = match vault {
        Some(v) => match v.put(
            ShadowKind::Cut,
            &cut_id,
            title,
            &archive_content,
            catalog,
            now_ms,
        ) {
            Ok(ref_id) => ref_id,
            Err(_) => {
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
        },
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

    // Update runtime state only after shadow backup succeeds.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionCircuitBreaker {
    pub consecutive_failures: u32,
    pub max_consecutive_failures: u32,
    pub thrash_count: u32,
    pub max_thrash_count: u32,
    pub user_cancel_count: u64,
}

impl Default for CompactionCircuitBreaker {
    fn default() -> Self {
        Self::new(3, 3)
    }
}

impl CompactionCircuitBreaker {
    pub fn new(max_failures: u32, max_thrash: u32) -> Self {
        Self {
            consecutive_failures: 0,
            max_consecutive_failures: max_failures.max(1),
            thrash_count: 0,
            max_thrash_count: max_thrash.max(1),
            user_cancel_count: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.consecutive_failures >= self.max_consecutive_failures
            || self.thrash_count >= self.max_thrash_count
    }

    pub fn check_allowed(&self) -> Result<(), LiveCutError> {
        if self.is_open() {
            return Err(LiveCutError::CircuitBreakerOpen {
                consecutive_failures: self.consecutive_failures,
                max_failures: self.max_consecutive_failures,
            });
        }
        Ok(())
    }

    pub fn record_outcome(&mut self, status: CompactionTerminalStatus, was_thrash: bool) {
        match status {
            CompactionTerminalStatus::CancelledByUser => {
                self.user_cancel_count = self.user_cancel_count.saturating_add(1);
                return;
            }
            CompactionTerminalStatus::Succeeded => self.consecutive_failures = 0,
            _ => self.consecutive_failures = self.consecutive_failures.saturating_add(1),
        }
        self.thrash_count = if was_thrash {
            self.thrash_count.saturating_add(1)
        } else {
            0
        };
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.max_consecutive_failures, self.max_thrash_count);
    }
}

#[derive(Debug, Default)]
pub struct CompactionLock(std::sync::Mutex<Option<String>>);

impl CompactionLock {
    pub fn new() -> Self {
        Self::default()
    }

    fn holder(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn is_locked(&self) -> bool {
        self.holder().is_some()
    }

    pub fn try_acquire(
        &self,
        id: impl Into<String>,
    ) -> Result<CompactionLockGuard<'_>, LiveCutError> {
        let id = id.into();
        let mut holder = self.holder();
        if let Some(active) = holder.as_ref() {
            return Err(LiveCutError::CompactionLocked(active.clone()));
        }
        *holder = Some(id.clone());
        Ok(CompactionLockGuard { lock: self, id })
    }
}

#[derive(Debug)]
pub struct CompactionLockGuard<'a> {
    lock: &'a CompactionLock,
    id: String,
}

impl CompactionLockGuard<'_> {
    pub fn compaction_id(&self) -> &str {
        &self.id
    }
}

impl Drop for CompactionLockGuard<'_> {
    fn drop(&mut self) {
        *self.lock.holder() = None;
    }
}

#[derive(Debug)]
pub struct CompactionClosureOutcome<T> {
    pub status: CompactionTerminalStatus,
    pub result: Result<T, LiveCutError>,
    pub closure_error: Option<LiveCutError>,
    pub lock_released: bool,
}

/// Admission errors precede the event lifecycle. Once admitted, even a panicking
/// worker gets a terminal event before the panic resumes.
pub fn run_compaction_with_guaranteed_closure<T, F, C>(
    lock: &CompactionLock,
    breaker: &mut CompactionCircuitBreaker,
    compaction_id: impl Into<String>,
    cancel: Option<&dyn CancelSignal>,
    work: F,
    close_event: C,
) -> Result<CompactionClosureOutcome<T>, LiveCutError>
where
    F: FnOnce() -> Result<T, LiveCutError>,
    C: FnOnce(CompactionTerminalStatus) -> Result<(), LiveCutError>,
{
    use CompactionTerminalStatus as Status;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    breaker.check_allowed()?;
    let guard = lock.try_acquire(compaction_id)?;
    let work_result = catch_unwind(AssertUnwindSafe(|| {
        check_cancel(cancel)?;
        let value = work()?;
        check_cancel(cancel)?;
        Ok(value)
    }));
    let status = match &work_result {
        Ok(Ok(_)) => Status::Succeeded,
        Ok(Err(LiveCutError::CancelledByUser)) => Status::CancelledByUser,
        Ok(Err(LiveCutError::TimedOut { .. })) => Status::TimedOut,
        _ => Status::PersistError,
    };
    let closed = catch_unwind(AssertUnwindSafe(|| close_event(status)));
    let status = if status != Status::CancelledByUser && !matches!(closed, Ok(Ok(()))) {
        Status::PersistError
    } else {
        status
    };
    breaker.record_outcome(status, false);
    drop(guard);
    Ok(CompactionClosureOutcome {
        status,
        result: work_result.unwrap_or_else(|err| resume_unwind(err)),
        closure_error: closed.unwrap_or_else(|err| resume_unwind(err)).err(),
        lock_released: true,
    })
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

fn compute_protected_prefix_end(
    canonical: &[CanonicalSegment],
    req: &CompactionRequest,
    policy: &LiveCutPolicy,
) -> usize {
    let wm_count = if policy.preserve_confirmed_prefix {
        req.confirmed_watermark
            .as_ref()
            .map_or(0, |wm| wm.confirmed_segment_count)
    } else {
        0
    };
    let system_prefix = canonical
        .iter()
        .take_while(|seg| matches!(seg.kind, SegmentKind::System | SegmentKind::Developer))
        .count();
    wm_count.max(system_prefix).min(canonical.len())
}

fn compute_shadow_left_floor(
    canonical: &[CanonicalSegment],
    req: &CompactionRequest,
    policy: &LiveCutPolicy,
) -> usize {
    let base = compute_protected_prefix_end(canonical, req, policy);
    let last_checkpoint_end = canonical
        .iter()
        .rposition(|seg| seg.segment_id.starts_with("spine-checkpoint-"))
        .map_or(0, |idx| idx + 1);
    base.max(last_checkpoint_end).min(canonical.len())
}

fn build_atomic_units(canonical: &[CanonicalSegment]) -> Vec<AtomicUnit> {
    let mut raw_intervals: Vec<(usize, usize, bool)> = Vec::new();

    for (idx, seg) in canonical.iter().enumerate() {
        if seg.kind == SegmentKind::AssistantMessage && !seg.tool_calls.is_empty() {
            let expected_ids: HashSet<&str> = seg
                .tool_calls
                .iter()
                .map(|call| call.call_id.as_str())
                .collect();
            let mut matched_ids: HashSet<&str> = HashSet::new();
            let mut max_end = idx;

            for (j, later) in canonical.iter().enumerate().skip(idx + 1) {
                if later.kind == SegmentKind::ToolOutput
                    && let Some(cid) = later.tool_call_id.as_deref()
                    && expected_ids.contains(cid)
                {
                    matched_ids.insert(cid);
                    max_end = max_end.max(j);
                }
            }

            let is_complete = !expected_ids.is_empty() && matched_ids.len() == expected_ids.len();
            raw_intervals.push((idx, max_end, is_complete));
        }
    }

    raw_intervals.sort_by_key(|&(start, end, _)| (start, end));

    let mut merged_tool_intervals: Vec<(usize, usize, bool)> = Vec::new();
    for (start, end, is_complete) in raw_intervals {
        if let Some(last) = merged_tool_intervals.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            last.2 = last.2 && is_complete;
        } else {
            merged_tool_intervals.push((start, end, is_complete));
        }
    }

    let mut units = Vec::with_capacity(canonical.len());
    let mut cursor = 0usize;
    for (start, end, is_complete) in merged_tool_intervals {
        while cursor < start {
            units.push(AtomicUnit {
                start: cursor,
                end: cursor,
                is_tool_round: false,
                is_complete_tool_round: false,
            });
            cursor += 1;
        }
        units.push(AtomicUnit {
            start,
            end,
            is_tool_round: true,
            is_complete_tool_round: is_complete,
        });
        cursor = end + 1;
    }
    while cursor < canonical.len() {
        units.push(AtomicUnit {
            start: cursor,
            end: cursor,
            is_tool_round: false,
            is_complete_tool_round: false,
        });
        cursor += 1;
    }

    units
}

fn snap_left_floor_to_unit_boundary(left_floor: usize, units: &[AtomicUnit], len: usize) -> usize {
    for unit in units {
        if unit.start < left_floor && left_floor <= unit.end {
            return (unit.end + 1).min(len);
        }
    }
    left_floor.min(len)
}

fn snap_right_ceiling_to_unit_boundary(right_ceiling: usize, units: &[AtomicUnit]) -> usize {
    for unit in units {
        if unit.start < right_ceiling && right_ceiling <= unit.end {
            return unit.start;
        }
    }
    right_ceiling
}

fn compute_hot_zone_right_ceiling(
    canonical: &[CanonicalSegment],
    units: &[AtomicUnit],
    policy: &LiveCutPolicy,
) -> usize {
    let tail_ceiling = canonical
        .len()
        .saturating_sub(policy.preserve_recent_tail_segments);
    let last_user_ceiling = canonical
        .iter()
        .rposition(|seg| seg.kind == SegmentKind::UserMessage)
        .unwrap_or(canonical.len());

    let tool_rounds_ceiling = if policy.preserve_recent_tool_rounds == 0 {
        canonical.len()
    } else {
        let complete_rounds: Vec<&AtomicUnit> =
            units.iter().filter(|u| u.is_complete_tool_round).collect();
        if complete_rounds.is_empty() {
            canonical.len()
        } else {
            let keep = policy
                .preserve_recent_tool_rounds
                .min(complete_rounds.len());
            complete_rounds[complete_rounds.len() - keep].start
        }
    };

    tail_ceiling.min(last_user_ceiling).min(tool_rounds_ceiling)
}

fn unit_has_unfit_failed_tool(
    canonical: &[CanonicalSegment],
    unit: AtomicUnit,
    max_summary_bytes: usize,
) -> bool {
    let card_overhead = SPINE_CHECKPOINT_HEADER.len() + 96;
    let body_budget = max_summary_bytes.saturating_sub(card_overhead);

    let mut diag_bytes = 0usize;
    let mut has_failed_tool = false;

    for seg in &canonical[unit.start..=unit.end] {
        if seg.kind == SegmentKind::ToolOutput && detect_tool_failure(true, None, &seg.content) {
            has_failed_tool = true;
            let diag_lines = extract_failure_diagnostic_lines(&seg.content);
            if diag_lines.is_empty() {
                diag_bytes = diag_bytes.saturating_add(seg.content.len());
            } else {
                for line in diag_lines {
                    diag_bytes = diag_bytes.saturating_add(line.len()).saturating_add(1);
                }
            }
        }
    }

    has_failed_tool && (diag_bytes > body_budget || diag_bytes > max_summary_bytes)
}

fn select_cuttable_range(
    canonical: &[CanonicalSegment],
    units: &[AtomicUnit],
    left_floor: usize,
    right_ceiling: usize,
    policy: &LiveCutPolicy,
) -> (Option<(usize, usize)>, bool) {
    if right_ceiling <= left_floor {
        return (None, false);
    }

    let candidate_units: Vec<AtomicUnit> = units
        .iter()
        .copied()
        .filter(|u| u.start >= left_floor && u.end < right_ceiling)
        .collect();

    if candidate_units.is_empty() {
        return (None, false);
    }

    let mut excluded_any_failure = false;
    let mut best_range: Option<(usize, usize)> = None;
    let mut best_tokens = 0u64;

    let mut cur_start: Option<usize> = None;
    let mut cur_end = 0usize;

    for unit in candidate_units {
        if unit_has_unfit_failed_tool(canonical, unit, policy.max_summary_bytes) {
            excluded_any_failure = true;
            if let Some(s) = cur_start.take() {
                let tokens =
                    estimate_tokens(&canonical[s..cur_end], policy.chars_per_token_estimate);
                if tokens > best_tokens || best_range.is_none() {
                    best_tokens = tokens;
                    best_range = Some((s, cur_end));
                }
            }
            continue;
        }

        if cur_start.is_none() {
            cur_start = Some(unit.start);
        }
        cur_end = unit.end + 1;
    }

    if let Some(s) = cur_start {
        let tokens = estimate_tokens(&canonical[s..cur_end], policy.chars_per_token_estimate);
        if tokens > best_tokens || best_range.is_none() {
            best_range = Some((s, cur_end));
        }
    }

    (best_range, excluded_any_failure)
}

fn build_spine_checkpoint_segment(
    cut_id: &str,
    shadow_ref: &str,
    turn_index: u64,
    folded: &[CanonicalSegment],
    max_summary_bytes: usize,
) -> CanonicalSegment {
    let header_block = format!(
        "{SPINE_CHECKPOINT_HEADER}\ncut_id={cut_id} turn={turn_index} folded={}\n",
        folded.len()
    );
    let footer_block = format!("\n[Shadow recall: {shadow_ref}]");

    let mut body = String::new();
    for seg in folded {
        if seg.kind == SegmentKind::ToolOutput && detect_tool_failure(true, None, &seg.content) {
            let diag_lines = extract_failure_diagnostic_lines(&seg.content);
            if !diag_lines.is_empty() {
                body.push_str(&format!("- {} (ToolOutput FAILED):", seg.segment_id));
                for line in diag_lines {
                    body.push('\n');
                    body.push_str("  ");
                    body.push_str(&line);
                }
                body.push('\n');
                continue;
            }
        }
        let single_line = seg.content.replace('\n', " ");
        body.push_str(&format!(
            "- {} ({:?}): {}\n",
            seg.segment_id,
            seg.kind,
            single_line.trim()
        ));
    }
    let body = body.trim_end_matches('\n');

    let full_content = if header_block.len().saturating_add(footer_block.len()) >= max_summary_bytes
    {
        truncate_utf8_bytes(
            &format!("{header_block}{body}{footer_block}"),
            max_summary_bytes,
        )
    } else {
        let body_budget = max_summary_bytes - header_block.len() - footer_block.len();
        let clipped_body = truncate_utf8_bytes(body, body_budget);
        format!("{header_block}{clipped_body}{footer_block}")
    };

    CanonicalSegment::new(
        format!("spine-checkpoint-{cut_id}"),
        SegmentKind::CompactedSummary,
        TrustTier::Agent,
        false,
        full_content,
        Vec::new(),
    )
}

fn build_summary_segment(
    turn_index: u64,
    folded: &[CanonicalSegment],
    max_summary_bytes: usize,
) -> CanonicalSegment {
    let mut raw = format!(
        "[live-cut summary turn={turn_index} folded={}]",
        folded.len()
    );
    for seg in folded {
        let single_line = seg.content.replace('\n', " ");
        raw.push('\n');
        raw.push_str(&format!(
            "- {} ({:?}): {}",
            seg.segment_id,
            seg.kind,
            single_line.trim()
        ));
    }
    let truncated = truncate_utf8_bytes(&raw, max_summary_bytes);
    CanonicalSegment::new(
        format!("live-cut-summary-t{turn_index}-n{}", folded.len()),
        SegmentKind::CompactedSummary,
        TrustTier::Agent,
        false,
        truncated,
        Vec::new(),
    )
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
