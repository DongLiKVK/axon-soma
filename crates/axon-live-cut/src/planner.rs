use std::collections::HashSet;

use axon_cache::canonicalize_segment;
use axon_protocol::{
    AttachmentRef, CanonicalSegment, DehydratedImageReceipt, SegmentKind, TrustTier,
};

use crate::ingress::{detect_tool_failure, extract_failure_diagnostic_lines};
use crate::policy::{
    CompactionRequest, CompactionTriggerDecision, LiveCutError, LiveCutPolicy,
    SPINE_CHECKPOINT_HEADER,
};
use crate::shadow::truncate_utf8_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AtomicUnit {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) is_tool_round: bool,
    pub(crate) is_complete_tool_round: bool,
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

pub(crate) fn compute_protected_prefix_end(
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

pub(crate) fn compute_shadow_left_floor(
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

pub(crate) fn build_atomic_units(canonical: &[CanonicalSegment]) -> Vec<AtomicUnit> {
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

pub(crate) fn snap_left_floor_to_unit_boundary(
    left_floor: usize,
    units: &[AtomicUnit],
    len: usize,
) -> usize {
    for unit in units {
        if unit.start < left_floor && left_floor <= unit.end {
            return (unit.end + 1).min(len);
        }
    }
    left_floor.min(len)
}

pub(crate) fn snap_right_ceiling_to_unit_boundary(
    right_ceiling: usize,
    units: &[AtomicUnit],
) -> usize {
    for unit in units {
        if unit.start < right_ceiling && right_ceiling <= unit.end {
            return unit.start;
        }
    }
    right_ceiling
}

pub(crate) fn compute_hot_zone_right_ceiling(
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

pub(crate) fn select_cuttable_range(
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

pub(crate) fn build_spine_checkpoint_segment(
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

pub(crate) fn build_summary_segment(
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
