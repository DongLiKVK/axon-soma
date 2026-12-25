use axon_budget::{BudgetLedger, TokenEstimateSource, compute_calibrated_token_estimate};
use axon_cache::{CacheBreakpointPolicy, canonicalize_segment, compute_prefix_fingerprint};
use axon_live_cut::{CompactionRequest, LiveCutPolicy, compact_prompt, estimate_tokens};
use axon_memory::MemoryStore;
use axon_ops_adapter::{LoadedToolSchema, OpsProvider};
use axon_protocol::{
    AttachmentRef, AttributedFragment, CanonicalSegment, PrefixCalibrationIdentity, SegmentKind,
    TrustTier, sha256_hex,
};

use crate::{
    AttachmentStore, ContextAssemblyOutcome, ContextAssemblyRequest, ContextError,
    ImageDehydrationPolicy, dehydrate_segments_for_projection, require_non_empty,
};

const DEFAULT_RESULT_PREVIEW_MAX_BYTES: usize = 4096;

/// L3 context orchestrator compiling attributed fragments, verified attachments,
/// progressive tool schemas, offloaded result previews, memory recall, real-budget
/// gates, and live-cut compaction into a deterministic [`axon_protocol::PromptPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextOrchestrator {
    pub live_cut_policy: LiveCutPolicy,
    pub breakpoint_policy: CacheBreakpointPolicy,
    pub result_preview_max_bytes: usize,
    pub dehydration_policy: ImageDehydrationPolicy,
}

impl Default for ContextOrchestrator {
    fn default() -> Self {
        Self {
            live_cut_policy: LiveCutPolicy::default(),
            breakpoint_policy: CacheBreakpointPolicy::default(),
            result_preview_max_bytes: DEFAULT_RESULT_PREVIEW_MAX_BYTES,
            dehydration_policy: ImageDehydrationPolicy::default(),
        }
    }
}

impl ContextOrchestrator {
    #[must_use]
    pub fn new(
        live_cut_policy: LiveCutPolicy,
        breakpoint_policy: CacheBreakpointPolicy,
        result_preview_max_bytes: usize,
    ) -> Self {
        Self {
            live_cut_policy,
            breakpoint_policy,
            result_preview_max_bytes,
            dehydration_policy: ImageDehydrationPolicy::default(),
        }
    }

    pub fn assemble(
        &self,
        req: &ContextAssemblyRequest,
        attachments: &dyn AttachmentStore,
        ops: &dyn OpsProvider,
        memory: Option<&dyn MemoryStore>,
        budget: Option<&BudgetLedger>,
    ) -> Result<ContextAssemblyOutcome, ContextError> {
        validate_request_metadata(req)?;
        let mut budget_warnings = check_real_budget(budget)?;
        validate_request_fragments(&req.fragments)?;
        let mut all_attachment_refs = req.attachments.clone();
        for fragment in &req.fragments {
            for att in &fragment.attachments {
                if !all_attachment_refs
                    .iter()
                    .any(|existing| existing.sha256 == att.sha256 && existing.id == att.id)
                {
                    all_attachment_refs.push(att.clone());
                }
            }
        }
        let verified_attachments = verify_attachments(&all_attachment_refs, attachments)?;
        let (loaded_tool_schemas, preview_fragments) =
            load_tools_and_previews(req, ops, self.result_preview_max_bytes)?;

        let (recalled_memory_ids, recalled_fragments) = recall_memory(req, memory)?;
        let mut segments = build_canonical_segments(
            req,
            &recalled_fragments,
            &preview_fragments,
            &req.attachments,
        );

        let tools_sha256 = compute_tools_sha256(&loaded_tool_schemas);
        let mut identity = build_prefix_identity(
            req,
            &segments,
            &tools_sha256,
            &compute_media_sha256(&segments),
        );
        let (mut full_heuristic, mut suffix_heuristic) = estimate_full_and_suffix(
            &segments,
            identity.prefix_segment_count,
            &self.live_cut_policy,
        );
        let mut estimate = compute_calibrated_token_estimate(
            req.prefix_calibration.as_ref(),
            &identity,
            suffix_heuristic,
            full_heuristic,
        );
        let effective_window_tokens = req.window_budget.as_ref().map_or_else(
            || self.live_cut_policy.effective_context_window_tokens(),
            |wb| wb.effective_budget_for_usage(req.shared_peer_tokens),
        );

        let dehydrated_images = dehydrate_segments_for_projection(
            &mut segments,
            &self.dehydration_policy,
            estimate.total_tokens,
            effective_window_tokens,
            req.checkpoint_dehydrate,
        );
        if !dehydrated_images.is_empty() {
            identity = build_prefix_identity(
                req,
                &segments,
                &tools_sha256,
                &compute_media_sha256(&segments),
            );
            (full_heuristic, suffix_heuristic) = estimate_full_and_suffix(
                &segments,
                identity.prefix_segment_count,
                &self.live_cut_policy,
            );
            estimate = compute_calibrated_token_estimate(
                req.prefix_calibration.as_ref(),
                &identity,
                suffix_heuristic,
                full_heuristic,
            );
        }

        if req.window_budget.is_some() && estimate.total_tokens > effective_window_tokens {
            budget_warnings.push(format!(
                "calibrated input tokens ({}) exceed effective context window ({effective_window_tokens})",
                estimate.total_tokens
            ));
        }

        let compaction_req = CompactionRequest {
            session_id: req.session_id.clone(),
            session_mode: req.session_mode,
            model_id: req.model_id.clone(),
            provider_id: req.provider_id.clone(),
            turn_index: req.turn_index,
            segments,
            active_tools: loaded_tool_schemas
                .iter()
                .map(|loaded| loaded.schema.clone())
                .collect(),
            confirmed_watermark: req.confirmed_watermark.clone(),
            capabilities: req.capabilities.clone(),
            previous_plan_id: req.previous_plan_id,
            calibrated_tokens_override: Some(estimate.total_tokens),
            dehydrate_on_checkpoint: req.checkpoint_dehydrate,
        };
        let mut outcome = compact_prompt(
            &compaction_req,
            &self.live_cut_policy,
            &self.breakpoint_policy,
        )?;
        outcome.report.dehydrated_image_count = dehydrated_images.len();

        Ok(ContextAssemblyOutcome {
            plan: outcome.plan,
            compaction_report: outcome.report,
            summary_segment: outcome.summary_segment,
            recalled_memory_ids,
            loaded_tool_schemas,
            verified_attachments,
            budget_warnings,
            effective_input_tokens: estimate.total_tokens,
            used_prefix_calibration: estimate.source
                == TokenEstimateSource::CalibratedPrefixPlusSuffix,
            prefix_identity: identity,
            dehydrated_images,
        })
    }
}

fn validate_request_metadata(req: &ContextAssemblyRequest) -> Result<(), ContextError> {
    require_non_empty("session_id", &req.session_id)?;
    require_non_empty("model_id", &req.model_id)?;
    require_non_empty("provider_id", &req.provider_id)?;
    Ok(())
}

fn check_real_budget(budget: Option<&BudgetLedger>) -> Result<Vec<String>, ContextError> {
    let Some(ledger) = budget else {
        return Ok(Vec::new());
    };
    let real = ledger.real_billed();
    let limits = ledger.limits();

    if let Some((used, hard)) = real.total_tokens.zip(limits.hard_token_limit)
        && used >= hard
    {
        return Err(ContextError::BudgetHardLimitBlocked(format!(
            "real billed tokens ({used}) reached hard limit ({hard})"
        )));
    }
    if let Some((used, hard)) = real.cost_micros.zip(limits.hard_cost_micros_limit)
        && used >= hard
    {
        return Err(ContextError::BudgetHardLimitBlocked(format!(
            "real billed cost ({used} micros) reached hard limit ({hard} micros)"
        )));
    }

    let mut warnings = Vec::new();
    if let Some((used, soft)) = real.total_tokens.zip(limits.soft_token_limit)
        && used >= soft
    {
        warnings.push(format!(
            "real billed tokens ({used}) reached soft limit ({soft})"
        ));
    }
    if let Some((used, soft)) = real.cost_micros.zip(limits.soft_cost_micros_limit)
        && used >= soft
    {
        warnings.push(format!(
            "real billed cost ({used} micros) reached soft limit ({soft} micros)"
        ));
    }
    Ok(warnings)
}

fn verify_attachments(
    refs: &[AttachmentRef],
    store: &dyn AttachmentStore,
) -> Result<Vec<AttachmentRef>, ContextError> {
    let mut verified = Vec::with_capacity(refs.len());
    for reference in refs {
        store.verify(reference)?;
        verified.push(reference.clone());
    }
    Ok(verified)
}

fn load_tools_and_previews(
    req: &ContextAssemblyRequest,
    ops: &dyn OpsProvider,
    max_preview_bytes: usize,
) -> Result<(Vec<LoadedToolSchema>, Vec<AttributedFragment>), ContextError> {
    let loaded = if req.requested_tool_names.is_empty() {
        Vec::new()
    } else {
        ops.load_schemas(&req.requested_tool_names)?
    };
    let mut previews = Vec::with_capacity(req.result_handles.len());
    for handle in &req.result_handles {
        let preview = ops.preview(handle, max_preview_bytes)?;
        previews.push(AttributedFragment {
            id: format!("result-preview-{}", handle.id),
            kind: SegmentKind::ToolOutput,
            trust_tier: TrustTier::Tool,
            source: format!("ops:result:{}", handle.id),
            content: preview,
            token_estimate: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            attachments: Vec::new(),
        });
    }
    Ok((loaded, previews))
}

fn validate_request_fragments(fragments: &[AttributedFragment]) -> Result<(), ContextError> {
    for fragment in fragments {
        require_non_empty("fragment.id", &fragment.id)?;
        let max_allowed = match fragment.kind {
            SegmentKind::CompactedSummary => TrustTier::Agent,
            SegmentKind::ToolOutput | SegmentKind::MemoryRecall => TrustTier::Tool,
            SegmentKind::System
            | SegmentKind::Developer
            | SegmentKind::UserMessage
            | SegmentKind::AssistantMessage
            | SegmentKind::AttachmentContext => TrustTier::User,
        };
        if fragment.trust_tier > max_allowed {
            return Err(ContextError::TrustPromotionForbidden {
                fragment_id: fragment.id.clone(),
                attempted: fragment.trust_tier,
                max_allowed,
            });
        }
    }
    Ok(())
}

fn recall_memory(
    req: &ContextAssemblyRequest,
    memory: Option<&dyn MemoryStore>,
) -> Result<(Vec<String>, Vec<AttributedFragment>), ContextError> {
    let (Some(query), Some(store)) = (&req.memory_query, memory) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let hits = store.recall(query)?;
    let mut ids = Vec::with_capacity(hits.len());
    let mut fragments = Vec::with_capacity(hits.len());
    for hit in hits {
        ids.push(hit.entry.entry_id);
        let mut fragment = hit.fragment;
        fragment.kind = SegmentKind::MemoryRecall;
        fragments.push(fragment);
    }
    Ok((ids, fragments))
}

fn build_canonical_segments(
    req: &ContextAssemblyRequest,
    recalled: &[AttributedFragment],
    previews: &[AttributedFragment],
    attachments: &[AttachmentRef],
) -> Vec<CanonicalSegment> {
    let leading_sys_dev = req
        .fragments
        .iter()
        .take_while(|f| matches!(f.kind, SegmentKind::System | SegmentKind::Developer))
        .count();
    let watermark_count = req
        .confirmed_watermark
        .as_ref()
        .map_or(0, |wm| wm.confirmed_segment_count);
    let cacheable_until = leading_sys_dev.max(watermark_count);

    let extra_attachment = usize::from(!attachments.is_empty());
    let mut segments = Vec::with_capacity(
        req.fragments.len() + recalled.len() + previews.len() + extra_attachment,
    );

    let all_fragments = req
        .fragments
        .iter()
        .chain(recalled.iter())
        .chain(previews.iter());
    for (idx, fragment) in all_fragments.enumerate() {
        let mut seg = CanonicalSegment::new(
            fragment.id.clone(),
            fragment.kind,
            fragment.trust_tier,
            idx < cacheable_until,
            fragment.content.clone(),
            fragment.attachments.clone(),
        );
        if !fragment.tool_calls.is_empty() {
            seg = seg.with_tool_calls(fragment.tool_calls.clone());
        }
        seg.tool_call_id = fragment.tool_call_id.clone();
        seg.tool_name = fragment.tool_name.clone();
        segments.push(canonicalize_segment(&seg));
    }

    if !attachments.is_empty() {
        let idx = segments.len();
        segments.push(build_attachment_segment(
            req.turn_index,
            idx < cacheable_until,
            attachments,
        ));
    }

    segments
}

fn build_attachment_segment(
    turn_index: u64,
    cacheable: bool,
    attachments: &[AttachmentRef],
) -> CanonicalSegment {
    let trust_tier = attachments
        .iter()
        .map(|att| att.trust_tier)
        .min()
        .unwrap_or(TrustTier::Agent);
    let mut lines = Vec::with_capacity(attachments.len());
    for att in attachments {
        let label = att.label.as_deref().unwrap_or("-");
        lines.push(format!(
            "attachment id={} media_type={} bytes={} sha256={} label={label}",
            att.id, att.media_type, att.byte_len, att.sha256
        ));
    }
    let seg = CanonicalSegment::new(
        format!("attachments-t{turn_index}"),
        SegmentKind::AttachmentContext,
        trust_tier,
        cacheable,
        lines.join("\n"),
        attachments.to_vec(),
    );
    canonicalize_segment(&seg)
}

fn compute_tools_sha256(tools: &[LoadedToolSchema]) -> String {
    let schemas: Vec<_> = tools.iter().map(|t| &t.schema).collect();
    let bytes = serde_json::to_vec(&schemas).unwrap_or_default();
    sha256_hex(&bytes)
}

fn compute_media_sha256(segments: &[CanonicalSegment]) -> String {
    let mut parts = Vec::new();
    for seg in segments {
        for att in &seg.attachments {
            parts.push(format!("{}:{}:{}", att.id, att.media_type, att.sha256));
        }
    }
    sha256_hex(parts.join("\n").as_bytes())
}

fn build_prefix_identity(
    req: &ContextAssemblyRequest,
    segments: &[CanonicalSegment],
    tools_sha256: &str,
    media_sha256: &str,
) -> PrefixCalibrationIdentity {
    let prefix_segment_count = segments.iter().take_while(|seg| seg.cacheable).count();
    let prefix_fp = compute_prefix_fingerprint(&segments[..prefix_segment_count]);
    PrefixCalibrationIdentity {
        generation: req.calibration_generation,
        prefix_sha256: prefix_fp.prefix_sha256,
        prefix_segment_count,
        tools_sha256: tools_sha256.to_string(),
        media_sha256: media_sha256.to_string(),
        model_id: req.model_id.clone(),
        provider_id: req.provider_id.clone(),
    }
}

fn estimate_full_and_suffix(
    segments: &[CanonicalSegment],
    prefix_segment_count: usize,
    policy: &LiveCutPolicy,
) -> (u64, u64) {
    let full = estimate_tokens(segments, policy.chars_per_token_estimate);
    let suffix = estimate_tokens(
        &segments[prefix_segment_count.min(segments.len())..],
        policy.chars_per_token_estimate,
    );
    (full, suffix)
}
