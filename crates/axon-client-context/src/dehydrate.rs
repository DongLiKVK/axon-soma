use axon_live_cut::dehydrate_historical_tool_images;
use axon_protocol::{CanonicalSegment, DehydratedImageReceipt, sha256_hex};
use serde::{Deserialize, Serialize};

use crate::{AttachmentStore, ContextError, validate_sha256_hex};

/// Policy controlling when historical tool images are dehydrated into text receipts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDehydrationPolicy {
    pub preserve_recent_tool_rounds: usize,
    pub budget_pressure_ratio_pct: u8,
    pub max_receipt_bytes: usize,
    pub force_on_checkpoint: bool,
}

impl Default for ImageDehydrationPolicy {
    fn default() -> Self {
        Self {
            preserve_recent_tool_rounds: 2,
            budget_pressure_ratio_pct: 60,
            max_receipt_bytes: 512,
            force_on_checkpoint: false,
        }
    }
}

/// Dehydrates historical tool images in the model projection on checkpoint or budget pressure.
pub fn dehydrate_segments_for_projection(
    segments: &mut [CanonicalSegment],
    policy: &ImageDehydrationPolicy,
    effective_tokens: u64,
    effective_window_tokens: u64,
    force: bool,
) -> Vec<DehydratedImageReceipt> {
    let pressure_threshold = effective_window_tokens
        .saturating_mul(u64::from(policy.budget_pressure_ratio_pct.min(100)))
        / 100;
    let under_pressure = effective_window_tokens > 0 && effective_tokens >= pressure_threshold;
    if !force && !policy.force_on_checkpoint && !under_pressure {
        return Vec::new();
    }
    dehydrate_historical_tool_images(
        segments,
        policy.preserve_recent_tool_rounds,
        policy.max_receipt_bytes,
    )
}

/// Rehydrates a persisted image blob by SHA-256 and verifies content integrity.
pub fn rehydrate_image_blob(
    store: &dyn AttachmentStore,
    sha256: &str,
) -> Result<Vec<u8>, ContextError> {
    validate_sha256_hex(sha256)?;
    let bytes = store.get(sha256)?;
    let actual = sha256_hex(&bytes);
    if actual != sha256 {
        return Err(ContextError::AttachmentDigestMismatch {
            id: sha256.to_string(),
            expected: sha256.to_string(),
            actual,
        });
    }
    Ok(bytes)
}
