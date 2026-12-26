#![forbid(unsafe_code)]

use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, ProviderCapabilities, SegmentKind, TrustTier, sha256_hex,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CacheError {
    #[error("segment ID is empty")]
    EmptySegmentId,
    #[error("segment {segment_id}: expected digest {expected}, computed {actual}")]
    ContentDigestMismatch {
        segment_id: String,
        expected: String,
        actual: String,
    },
    #[error("attachment {attachment_id}: invalid SHA-256 {sha256}")]
    InvalidAttachmentDigest {
        attachment_id: String,
        sha256: String,
    },
    #[error("invalid breakpoint policy: {0}")]
    InvalidBreakpointPolicy(&'static str),
    #[error("watermark discontinuity at turn {turn_index}: {reason}")]
    WatermarkContinuityMismatch { turn_index: u64, reason: String },
}

pub fn canonicalize_segment(seg: &CanonicalSegment) -> CanonicalSegment {
    let mut out = seg.clone();
    out.content = seg.content.replace("\r\n", "\n");
    out.content_sha256 = sha256_hex(out.content.as_bytes());
    out.attachments
        .sort_by(|a, b| (&a.id, &a.sha256, &a.uri).cmp(&(&b.id, &b.sha256, &b.uri)));
    out
}

pub fn verify_segment_integrity(seg: &CanonicalSegment) -> Result<(), CacheError> {
    if seg.segment_id.trim().is_empty() {
        return Err(CacheError::EmptySegmentId);
    }
    let actual = sha256_hex(seg.content.as_bytes());
    if actual != seg.content_sha256 {
        return Err(CacheError::ContentDigestMismatch {
            segment_id: seg.segment_id.clone(),
            expected: seg.content_sha256.clone(),
            actual,
        });
    }
    for a in &seg.attachments {
        if a.sha256.len() != 64
            || !a
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(CacheError::InvalidAttachmentDigest {
                attachment_id: a.id.clone(),
                sha256: a.sha256.clone(),
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixFingerprint {
    pub segment_count: usize,
    pub prefix_bytes: u64,
    pub prefix_sha256: String,
    pub segment_digests: Vec<String>,
}

fn frame(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

mod drift;

pub use drift::*;

fn segment_digest(seg: &CanonicalSegment) -> String {
    let mut hash = Sha256::new();
    hash.update(b"axon-cache/segment/v1\0");
    // Protocol enums and attachment records contain only JSON-compatible fields.
    frame(&mut hash, seg.segment_id.as_bytes());
    frame(
        &mut hash,
        &serde_json::to_vec(&seg.kind).expect("serializable segment kind"),
    );
    frame(
        &mut hash,
        &serde_json::to_vec(&seg.trust_tier).expect("serializable trust tier"),
    );
    frame(&mut hash, &[u8::from(seg.cacheable)]);
    frame(&mut hash, seg.content_sha256.as_bytes());
    frame(
        &mut hash,
        &serde_json::to_vec(&seg.attachments).expect("serializable attachment refs"),
    );
    if !seg.tool_calls.is_empty() {
        hash.update(b"\x01tc");
        frame(
            &mut hash,
            &serde_json::to_vec(&seg.tool_calls).expect("serializable tool call metadata"),
        );
    }
    if let Some(call_id) = &seg.tool_call_id {
        hash.update(b"\x02tcid");
        frame(&mut hash, call_id.as_bytes());
    }
    if let Some(tool_name) = &seg.tool_name {
        hash.update(b"\x03tname");
        frame(&mut hash, tool_name.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn fingerprint(
    segments: &[CanonicalSegment],
    mut visit: impl FnMut(usize, u64, &Sha256),
) -> PrefixFingerprint {
    let mut hash = Sha256::new();
    hash.update(b"axon-cache/prefix/v1\0");
    let mut prefix_bytes = 0;
    let mut segment_digests = Vec::with_capacity(segments.len());
    for (index, seg) in segments.iter().enumerate() {
        let digest = segment_digest(seg);
        frame(&mut hash, digest.as_bytes());
        segment_digests.push(digest);
        prefix_bytes += seg.content.len() as u64;
        visit(index, prefix_bytes, &hash);
    }
    PrefixFingerprint {
        segment_count: segments.len(),
        prefix_bytes,
        segment_digests,
        prefix_sha256: format!("{:x}", hash.finalize()),
    }
}

pub fn compute_prefix_fingerprint(segments: &[CanonicalSegment]) -> PrefixFingerprint {
    fingerprint(segments, |_, _, _| {})
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheBreakpointPolicy {
    pub max_breakpoints: usize,
    pub min_prefix_bytes: u64,
    pub chars_per_token_estimate: u64,
}

impl Default for CacheBreakpointPolicy {
    fn default() -> Self {
        Self {
            max_breakpoints: 4,
            min_prefix_bytes: 256,
            chars_per_token_estimate: 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheBreakpoint {
    pub segment_index: usize,
    pub covered_segments: usize,
    pub cumulative_bytes: u64,
    pub estimated_tokens: u64,
    pub prefix_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheBreakpointPlan {
    pub stable_prefix_segments: usize,
    pub prefix_fingerprint: PrefixFingerprint,
    pub breakpoints: Vec<CacheBreakpoint>,
    pub caching_disabled_by_capability: bool,
}

pub fn plan_cache_breakpoints(
    segments: &[CanonicalSegment],
    policy: &CacheBreakpointPolicy,
    capabilities: Option<&ProviderCapabilities>,
) -> Result<CacheBreakpointPlan, CacheError> {
    if policy.max_breakpoints == 0 {
        return Err(CacheError::InvalidBreakpointPolicy(
            "max_breakpoints must be positive",
        ));
    }
    if policy.chars_per_token_estimate == 0 {
        return Err(CacheError::InvalidBreakpointPolicy(
            "chars_per_token_estimate must be positive",
        ));
    }
    let disabled = capabilities.and_then(|c| c.supports_prefix_cache) == Some(false);
    let min_tokens = capabilities
        .and_then(|c| c.min_cacheable_prefix_tokens)
        .unwrap_or(0);
    let count = segments.iter().take_while(|s| s.cacheable).count();
    let stable = &segments[..count];
    for seg in stable {
        verify_segment_integrity(seg)?;
    }
    // Prefer the longest eligible prefixes, retaining them in segment order.
    let mut breakpoints = Vec::new();
    let mut chars = 0_u64;
    let prefix_fingerprint = fingerprint(stable, |index, bytes, hash| {
        if disabled || index < count.saturating_sub(policy.max_breakpoints) {
            if !disabled {
                chars += stable[index].content.chars().count() as u64;
            }
            return;
        }
        chars += stable[index].content.chars().count() as u64;
        let estimated_tokens = chars.div_ceil(policy.chars_per_token_estimate);
        if bytes >= policy.min_prefix_bytes && estimated_tokens >= min_tokens {
            breakpoints.push(CacheBreakpoint {
                segment_index: index,
                covered_segments: index + 1,
                cumulative_bytes: bytes,
                estimated_tokens,
                prefix_sha256: format!("{:x}", hash.clone().finalize()),
            });
        }
    });
    Ok(CacheBreakpointPlan {
        stable_prefix_segments: count,
        prefix_fingerprint,
        breakpoints,
        caching_disabled_by_capability: disabled,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriftReason {
    PrefixTruncated {
        previous_len: usize,
        current_len: usize,
    },
    SegmentAddedAtTail {
        index: usize,
    },
    SegmentIdChanged {
        previous: String,
        current: String,
    },
    KindChanged {
        previous: SegmentKind,
        current: SegmentKind,
    },
    TrustTierChanged {
        previous: TrustTier,
        current: TrustTier,
    },
    CacheableChanged {
        previous: bool,
        current: bool,
    },
    ContentMutated {
        previous_sha256: String,
        current_sha256: String,
    },
    AttachmentsChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixStabilityDiff {
    pub is_stable: bool,
    pub shared_prefix_segments: usize,
    pub previous_prefix_sha256: String,
    pub current_prefix_sha256: String,
    pub first_drift_index: Option<usize>,
    pub drift_reason: Option<DriftReason>,
}

pub fn diff_prefix_stability(
    previous: &[CanonicalSegment],
    current: &[CanonicalSegment],
) -> PrefixStabilityDiff {
    use DriftReason::*;
    let old = compute_prefix_fingerprint(previous);
    let new = compute_prefix_fingerprint(current);
    let shared = old
        .segment_digests
        .iter()
        .zip(&new.segment_digests)
        .take_while(|(a, b)| a == b)
        .count();
    let drift_reason = match (previous.get(shared), current.get(shared)) {
        (None, None) => None,
        (None, Some(_)) => Some(SegmentAddedAtTail { index: shared }),
        (Some(_), None) => Some(PrefixTruncated {
            previous_len: previous.len(),
            current_len: current.len(),
        }),
        (Some(a), Some(b)) => Some(if a.segment_id != b.segment_id {
            SegmentIdChanged {
                previous: a.segment_id.clone(),
                current: b.segment_id.clone(),
            }
        } else if a.kind != b.kind {
            KindChanged {
                previous: a.kind,
                current: b.kind,
            }
        } else if a.trust_tier != b.trust_tier {
            TrustTierChanged {
                previous: a.trust_tier,
                current: b.trust_tier,
            }
        } else if a.cacheable != b.cacheable {
            CacheableChanged {
                previous: a.cacheable,
                current: b.cacheable,
            }
        } else if a.content_sha256 != b.content_sha256 {
            ContentMutated {
                previous_sha256: a.content_sha256.clone(),
                current_sha256: b.content_sha256.clone(),
            }
        } else {
            AttachmentsChanged
        }),
    };
    PrefixStabilityDiff {
        is_stable: drift_reason.is_none(),
        shared_prefix_segments: shared,
        previous_prefix_sha256: old.prefix_sha256,
        current_prefix_sha256: new.prefix_sha256,
        first_drift_index: drift_reason.as_ref().map(|_| shared),
        drift_reason,
    }
}

pub fn verify_watermark_continuity(
    watermark: &ConfirmedWatermark,
    current: &[CanonicalSegment],
) -> Result<PrefixFingerprint, CacheError> {
    let mismatch = |reason: String| CacheError::WatermarkContinuityMismatch {
        turn_index: watermark.turn_index,
        reason,
    };
    let count = watermark.confirmed_segment_count;
    let prefix = current.get(..count).ok_or_else(|| {
        mismatch(format!(
            "prefix truncated: expected {count} segments, found {}",
            current.len()
        ))
    })?;
    for seg in prefix {
        verify_segment_integrity(seg).map_err(|err| mismatch(err.to_string()))?;
    }
    let fingerprint = compute_prefix_fingerprint(prefix);
    if fingerprint.prefix_sha256 != watermark.prefix_sha256 {
        return Err(mismatch("confirmed prefix digest changed".into()));
    }
    Ok(fingerprint)
}

#[cfg(test)]
mod tests;
