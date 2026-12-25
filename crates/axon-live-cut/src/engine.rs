use axon_cache::{
    CacheBreakpointPlan, CacheBreakpointPolicy, CacheError, PrefixStabilityDiff,
    canonicalize_segment, compute_prefix_fingerprint, diff_prefix_stability,
    plan_cache_breakpoints, verify_segment_integrity, verify_watermark_continuity,
};
use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, PromptPlan, ProtocolError, ProviderCapabilities,
    SegmentKind, SessionMode, ToolSchema, TrustTier,
};
use axon_session::{SessionError, SessionSnapshot, is_valid_sha256_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LiveCutError {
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveCutPolicy {
    pub trigger_total_tokens: u64,
    pub target_total_tokens: u64,
    pub preserve_recent_tail_segments: usize,
    pub chars_per_token_estimate: u64,
    pub max_summary_bytes: usize,
    pub preserve_confirmed_prefix: bool,
}

impl Default for LiveCutPolicy {
    fn default() -> Self {
        Self {
            trigger_total_tokens: 6000,
            target_total_tokens: 4000,
            preserve_recent_tail_segments: 4,
            chars_per_token_estimate: 4,
            max_summary_bytes: 2048,
            preserve_confirmed_prefix: true,
        }
    }
}

impl LiveCutPolicy {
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
        Ok(())
    }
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionReport {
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionOutcome {
    pub plan: PromptPlan,
    pub summary_segment: Option<CanonicalSegment>,
    pub report: CompactionReport,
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
    total_chars.div_ceil(chars_per_token)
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

    let decision = evaluate_trigger(&canonical, policy)?;
    let triggered = matches!(decision, CompactionTriggerDecision::Triggered { .. });
    let estimated_tokens_before = estimate_tokens(&canonical, policy.chars_per_token_estimate);
    let protected_prefix_end = compute_protected_prefix_end(&canonical, req, policy);
    let tail_start = canonical
        .len()
        .saturating_sub(policy.preserve_recent_tail_segments)
        .max(protected_prefix_end);
    let preserved_tail_segments = canonical.len() - tail_start;

    let (output_segments, summary_segment, folded_segment_count) =
        if triggered && tail_start > protected_prefix_end {
            let folded = &canonical[protected_prefix_end..tail_start];
            let summary = build_summary_segment(req.turn_index, folded, policy.max_summary_bytes);
            let mut merged = Vec::with_capacity(protected_prefix_end + 1 + preserved_tail_segments);
            merged.extend_from_slice(&canonical[..protected_prefix_end]);
            merged.push(summary.clone());
            merged.extend_from_slice(&canonical[tail_start..]);
            (merged, Some(summary), folded.len())
        } else {
            (canonical.clone(), None, 0)
        };

    let prefix_stability = diff_prefix_stability(&canonical, &output_segments);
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
        .map_or(protected_prefix_end, |wm| {
            wm.confirmed_segment_count.max(protected_prefix_end)
        });
    let prefix_preserved = prefix_stability.shared_prefix_segments >= required_prefix;
    let estimated_tokens_after = estimate_tokens(&output_segments, policy.chars_per_token_estimate);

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
        triggered,
        segments_before: canonical.len(),
        segments_after: output_segments.len(),
        folded_segment_count,
        estimated_tokens_before,
        estimated_tokens_after,
        protected_prefix_segments: protected_prefix_end,
        preserved_tail_segments,
        prefix_preserved,
        prefix_stability,
        breakpoint_plan,
    };

    Ok(CompactionOutcome {
        plan,
        summary_segment,
        report,
    })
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
    };
    compact_prompt(&req, policy, breakpoint_policy)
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

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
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
