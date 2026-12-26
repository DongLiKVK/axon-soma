use std::fmt::Write as _;

use axon_protocol::{CanonicalSegment, SegmentKind};
use serde::{Deserialize, Serialize};

use crate::{PrefixStabilityDiff, compute_prefix_fingerprint, diff_prefix_stability};

/// Specific segment or structural attribute that caused prefix drift between two snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftFieldKind {
    PrefixTruncated,
    SegmentAddedAtTail,
    SegmentId,
    SegmentKind,
    TrustTier,
    Cacheable,
    Content,
    Attachments,
    ToolCalls,
    ToolCallId,
    ToolName,
}

impl DriftFieldKind {
    fn label(self) -> &'static str {
        match self {
            Self::PrefixTruncated => "prefix_truncated",
            Self::SegmentAddedAtTail => "segment_added_at_tail",
            Self::SegmentId => "segment_id",
            Self::SegmentKind => "segment_kind",
            Self::TrustTier => "trust_tier",
            Self::Cacheable => "cacheable",
            Self::Content => "content",
            Self::Attachments => "attachments",
            Self::ToolCalls => "tool_calls",
            Self::ToolCallId => "tool_call_id",
            Self::ToolName => "tool_name",
        }
    }
}

/// Per-segment drift details pinpointing every field change at a given segment index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentDriftDetail {
    pub segment_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_segment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_segment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_kind: Option<SegmentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_kind: Option<SegmentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_digest: Option<String>,
    pub changed_fields: Vec<DriftFieldKind>,
    pub invalidated_bytes_from_here: u64,
    pub summary: String,
}

/// Cross-turn prefix drift diagnostic report quantifying cache preservation and blast radius.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrefixDriftReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_turn: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_turn: Option<u64>,
    pub prefix_identical: bool,
    pub append_only_preserved: bool,
    pub cache_preserved: bool,
    pub shared_prefix_segments: usize,
    pub shared_prefix_bytes: u64,
    pub previous_prefix_bytes: u64,
    pub current_prefix_bytes: u64,
    pub invalidated_prefix_bytes: u64,
    pub retained_prefix_ratio: f64,
    pub previous_prefix_sha256: String,
    pub current_prefix_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_invalidation: Option<SegmentDriftDetail>,
    pub all_drifts: Vec<SegmentDriftDetail>,
    pub stability_diff: PrefixStabilityDiff,
}

impl PrefixDriftReport {
    /// Renders a concise, human-readable diagnostic summary pinpointing the first invalidation.
    #[must_use]
    pub fn format_diagnostic(&self) -> String {
        let turn_ctx = match (self.previous_turn, self.current_turn) {
            (Some(prev), Some(curr)) => format!("turn {prev} -> {curr}"),
            (Some(prev), None) => format!("turn {prev} -> current"),
            (None, Some(curr)) => format!("previous -> turn {curr}"),
            (None, None) => "previous -> current".to_string(),
        };

        if self.prefix_identical {
            return format!(
                "prefix preserved ({turn_ctx}): identical ({} segments, {} bytes, ratio=1.00)",
                self.shared_prefix_segments, self.shared_prefix_bytes
            );
        }

        if self.append_only_preserved {
            return format!(
                "prefix preserved ({turn_ctx}): append-only ({} shared segments, {} shared bytes, ratio={:.2}, {} drift entries)",
                self.shared_prefix_segments,
                self.shared_prefix_bytes,
                self.retained_prefix_ratio,
                self.all_drifts.len()
            );
        }

        let mut out = format!(
            "prefix invalidated ({turn_ctx}): {} invalidated bytes (shared {} segments / {} bytes, ratio={:.2})",
            self.invalidated_prefix_bytes,
            self.shared_prefix_segments,
            self.shared_prefix_bytes,
            self.retained_prefix_ratio
        );

        if let Some(first) = &self.first_invalidation {
            let seg_id = first
                .previous_segment_id
                .as_deref()
                .or(first.current_segment_id.as_deref())
                .unwrap_or("<none>");
            let fields: Vec<&str> = first.changed_fields.iter().map(|f| f.label()).collect();
            let _ = write!(
                out,
                "; first drift at segment_index={} segment_id='{seg_id}' changed_fields=[{}] invalidated_bytes_from_here={}",
                first.segment_index,
                fields.join(","),
                first.invalidated_bytes_from_here
            );
        }

        out
    }
}

/// Computes a cross-turn prefix drift diagnostic report without turn indices.
#[must_use]
pub fn diagnose_prefix_drift(
    previous: &[CanonicalSegment],
    current: &[CanonicalSegment],
) -> PrefixDriftReport {
    build_drift_report(None, previous, None, current)
}

/// Computes a cross-turn prefix drift diagnostic report annotated with turn indices.
#[must_use]
pub fn diagnose_turn_prefix_drift(
    previous_turn: u64,
    previous: &[CanonicalSegment],
    current_turn: u64,
    current: &[CanonicalSegment],
) -> PrefixDriftReport {
    build_drift_report(Some(previous_turn), previous, Some(current_turn), current)
}

fn build_drift_report(
    previous_turn: Option<u64>,
    previous: &[CanonicalSegment],
    current_turn: Option<u64>,
    current: &[CanonicalSegment],
) -> PrefixDriftReport {
    let old_fp = compute_prefix_fingerprint(previous);
    let new_fp = compute_prefix_fingerprint(current);
    let stability_diff = diff_prefix_stability(previous, current);

    let shared_prefix_segments = old_fp
        .segment_digests
        .iter()
        .zip(&new_fp.segment_digests)
        .take_while(|(a, b)| a == b)
        .count();

    let shared_prefix_bytes: u64 = previous[..shared_prefix_segments]
        .iter()
        .map(|s| s.content.len() as u64)
        .sum();
    let previous_prefix_bytes = old_fp.prefix_bytes;
    let current_prefix_bytes = new_fp.prefix_bytes;
    let invalidated_prefix_bytes = previous_prefix_bytes.saturating_sub(shared_prefix_bytes);
    let retained_prefix_ratio = if previous_prefix_bytes == 0 {
        1.0
    } else {
        shared_prefix_bytes as f64 / previous_prefix_bytes as f64
    };

    let mut suffix_bytes = vec![0u64; previous.len() + 1];
    for idx in (0..previous.len()).rev() {
        suffix_bytes[idx] =
            suffix_bytes[idx + 1].saturating_add(previous[idx].content.len() as u64);
    }

    let max_len = previous.len().max(current.len());
    let mut all_drifts = Vec::new();
    for idx in 0..max_len {
        let prev_seg = previous.get(idx);
        let curr_seg = current.get(idx);
        let prev_digest = old_fp.segment_digests.get(idx).cloned();
        let curr_digest = new_fp.segment_digests.get(idx).cloned();

        if prev_digest == curr_digest && prev_seg.is_some() && curr_seg.is_some() {
            continue;
        }

        let changed_fields = collect_changed_fields(prev_seg, curr_seg);
        if changed_fields.is_empty() {
            continue;
        }

        let invalidated_bytes_from_here = if prev_seg.is_some() {
            suffix_bytes.get(idx).copied().unwrap_or(0)
        } else {
            0
        };

        let summary = format_segment_drift_summary(
            idx,
            prev_seg,
            curr_seg,
            &changed_fields,
            invalidated_bytes_from_here,
        );

        all_drifts.push(SegmentDriftDetail {
            segment_index: idx,
            previous_segment_id: prev_seg.map(|s| s.segment_id.clone()),
            current_segment_id: curr_seg.map(|s| s.segment_id.clone()),
            previous_kind: prev_seg.map(|s| s.kind),
            current_kind: curr_seg.map(|s| s.kind),
            previous_digest: prev_digest,
            current_digest: curr_digest,
            changed_fields,
            invalidated_bytes_from_here,
            summary,
        });
    }

    let prefix_identical = stability_diff.is_stable && all_drifts.is_empty();
    let append_only_preserved = shared_prefix_segments == previous.len();
    let cache_preserved = prefix_identical || append_only_preserved;
    let first_invalidation = all_drifts.first().cloned();

    PrefixDriftReport {
        previous_turn,
        current_turn,
        prefix_identical,
        append_only_preserved,
        cache_preserved,
        shared_prefix_segments,
        shared_prefix_bytes,
        previous_prefix_bytes,
        current_prefix_bytes,
        invalidated_prefix_bytes,
        retained_prefix_ratio,
        previous_prefix_sha256: old_fp.prefix_sha256,
        current_prefix_sha256: new_fp.prefix_sha256,
        first_invalidation,
        all_drifts,
        stability_diff,
    }
}

fn collect_changed_fields(
    previous: Option<&CanonicalSegment>,
    current: Option<&CanonicalSegment>,
) -> Vec<DriftFieldKind> {
    match (previous, current) {
        (Some(_), None) => vec![DriftFieldKind::PrefixTruncated],
        (None, Some(_)) => vec![DriftFieldKind::SegmentAddedAtTail],
        (None, None) => Vec::new(),
        (Some(a), Some(b)) => {
            let mut fields = Vec::new();
            if a.segment_id != b.segment_id {
                fields.push(DriftFieldKind::SegmentId);
            }
            if a.kind != b.kind {
                fields.push(DriftFieldKind::SegmentKind);
            }
            if a.trust_tier != b.trust_tier {
                fields.push(DriftFieldKind::TrustTier);
            }
            if a.cacheable != b.cacheable {
                fields.push(DriftFieldKind::Cacheable);
            }
            if a.content_sha256 != b.content_sha256 || a.content != b.content {
                fields.push(DriftFieldKind::Content);
            }
            if a.attachments != b.attachments {
                fields.push(DriftFieldKind::Attachments);
            }
            if a.tool_calls != b.tool_calls {
                fields.push(DriftFieldKind::ToolCalls);
            }
            if a.tool_call_id != b.tool_call_id {
                fields.push(DriftFieldKind::ToolCallId);
            }
            if a.tool_name != b.tool_name {
                fields.push(DriftFieldKind::ToolName);
            }
            fields
        }
    }
}

fn format_segment_drift_summary(
    index: usize,
    previous: Option<&CanonicalSegment>,
    current: Option<&CanonicalSegment>,
    changed_fields: &[DriftFieldKind],
    invalidated_bytes_from_here: u64,
) -> String {
    let labels: Vec<&str> = changed_fields.iter().map(|f| f.label()).collect();
    match (previous, current) {
        (Some(prev), None) => format!(
            "segment[{index}] '{}' truncated (invalidates {invalidated_bytes_from_here} bytes)",
            prev.segment_id
        ),
        (None, Some(curr)) => format!(
            "segment[{index}] '{}' appended at tail (preserves prior prefix)",
            curr.segment_id
        ),
        (Some(prev), Some(curr)) => {
            if prev.segment_id == curr.segment_id {
                format!(
                    "segment[{index}] '{}' mutated fields [{}] (invalidates {invalidated_bytes_from_here} bytes)",
                    prev.segment_id,
                    labels.join(", ")
                )
            } else {
                format!(
                    "segment[{index}] '{}' -> '{}' changed fields [{}] (invalidates {invalidated_bytes_from_here} bytes)",
                    prev.segment_id,
                    curr.segment_id,
                    labels.join(", ")
                )
            }
        }
        (None, None) => format!("segment[{index}] unchanged"),
    }
}
