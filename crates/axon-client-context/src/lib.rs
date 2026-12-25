#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use axon_budget::BudgetError;
use axon_cache::CacheError;
use axon_live_cut::{CompactionReport, LiveCutError};
use axon_memory::{MemoryError, MemoryQuery};
use axon_ops_adapter::{LoadedToolSchema, OpsError, ResultHandle};
use axon_protocol::{
    AttachmentRef, AttributedFragment, CanonicalSegment, ConfirmedWatermark, ContextWindowBudget,
    DehydratedImageReceipt, PrefixCalibrationIdentity, PrefixUsageCalibration, PromptPlan,
    ProtocolError, ProviderCapabilities, SessionMode, TrustTier, sha256_hex,
};
use axon_session::SessionError;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

mod dehydrate;
mod orchestrator;
#[cfg(test)]
mod tests;

pub use dehydrate::*;
pub use orchestrator::*;

/// Errors produced during L3 context assembly, attachment verification, or budget enforcement.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ContextError {
    #[error("context I/O error: {0}")]
    Io(String),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error(transparent)]
    Ops(#[from] OpsError),
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    LiveCut(#[from] LiveCutError),
    #[error(transparent)]
    Memory(#[from] MemoryError),
    #[error(transparent)]
    Budget(#[from] BudgetError),
    #[error("attachment not found for digest '{0}'")]
    AttachmentNotFound(String),
    #[error("attachment '{id}' digest mismatch: expected {expected}, actual {actual}")]
    AttachmentDigestMismatch {
        id: String,
        expected: String,
        actual: String,
    },
    #[error(
        "trust promotion forbidden for fragment '{fragment_id}': attempted {attempted:?}, max allowed {max_allowed:?}"
    )]
    TrustPromotionForbidden {
        fragment_id: String,
        attempted: TrustTier,
        max_allowed: TrustTier,
    },
    #[error("real budget hard limit blocked assembly: {0}")]
    BudgetHardLimitBlocked(String),
    #[error("invalid context input: {0}")]
    InvalidInput(String),
}

/// Content-addressed store for out-of-band binary attachments referenced by prompt segments.
pub trait AttachmentStore: std::fmt::Debug {
    fn put(
        &mut self,
        id: &str,
        media_type: &str,
        uri: &str,
        trust_tier: TrustTier,
        label: Option<String>,
        bytes: &[u8],
    ) -> Result<AttachmentRef, ContextError>;

    fn get(&self, sha256: &str) -> Result<Vec<u8>, ContextError>;

    fn verify(&self, reference: &AttachmentRef) -> Result<(), ContextError> {
        validate_sha256_hex(&reference.sha256)?;
        let bytes = self.get(&reference.sha256)?;
        let actual = sha256_hex(&bytes);
        if actual != reference.sha256 {
            return Err(ContextError::AttachmentDigestMismatch {
                id: reference.id.clone(),
                expected: reference.sha256.clone(),
                actual,
            });
        }
        let actual_len = bytes.len() as u64;
        if reference.byte_len != actual_len {
            return Err(ContextError::InvalidInput(format!(
                "attachment '{}' byte_len mismatch: expected {}, actual {actual_len}",
                reference.id, reference.byte_len
            )));
        }
        Ok(())
    }
}

/// In-memory content-addressed [`AttachmentStore`] backed by a sorted map.
#[derive(Debug, Default, Clone)]
pub struct InMemoryAttachmentStore {
    blobs: BTreeMap<String, Vec<u8>>,
}

impl InMemoryAttachmentStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl AttachmentStore for InMemoryAttachmentStore {
    fn put(
        &mut self,
        id: &str,
        media_type: &str,
        uri: &str,
        trust_tier: TrustTier,
        label: Option<String>,
        bytes: &[u8],
    ) -> Result<AttachmentRef, ContextError> {
        let reference = build_attachment_ref(id, media_type, uri, trust_tier, label, bytes)?;
        self.blobs.insert(reference.sha256.clone(), bytes.to_vec());
        Ok(reference)
    }

    fn get(&self, sha256: &str) -> Result<Vec<u8>, ContextError> {
        validate_sha256_hex(sha256)?;
        self.blobs
            .get(sha256)
            .cloned()
            .ok_or_else(|| ContextError::AttachmentNotFound(sha256.to_string()))
    }
}

/// Filesystem-backed content-addressed [`AttachmentStore`] storing blobs as `<sha256>.blob`.
#[derive(Debug, Clone)]
pub struct FileAttachmentStore {
    root: PathBuf,
}

impl FileAttachmentStore {
    /// Opens an existing attachment root directory or creates it recursively.
    pub fn open_or_create(root: impl AsRef<Path>) -> Result<Self, ContextError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root).map_err(|err| ContextError::Io(err.to_string()))?;
        Ok(Self { root })
    }

    /// Returns the root directory storing `<sha256>.blob` files.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn blob_path(&self, sha256: &str) -> Result<PathBuf, ContextError> {
        validate_sha256_hex(sha256)?;
        Ok(self.root.join(format!("{sha256}.blob")))
    }
}

impl AttachmentStore for FileAttachmentStore {
    fn put(
        &mut self,
        id: &str,
        media_type: &str,
        uri: &str,
        trust_tier: TrustTier,
        label: Option<String>,
        bytes: &[u8],
    ) -> Result<AttachmentRef, ContextError> {
        let reference = build_attachment_ref(id, media_type, uri, trust_tier, label, bytes)?;
        let path = self.blob_path(&reference.sha256)?;
        fs::write(path, bytes).map_err(|err| ContextError::Io(err.to_string()))?;
        Ok(reference)
    }

    fn get(&self, sha256: &str) -> Result<Vec<u8>, ContextError> {
        let path = self.blob_path(sha256)?;
        fs::read(path).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                ContextError::AttachmentNotFound(sha256.to_string())
            } else {
                ContextError::Io(err.to_string())
            }
        })
    }
}

/// Input parameters for a single L3 context assembly pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextAssemblyRequest {
    pub session_id: String,
    pub session_mode: SessionMode,
    pub model_id: String,
    pub provider_id: String,
    pub turn_index: u64,
    pub fragments: Vec<AttributedFragment>,
    pub attachments: Vec<AttachmentRef>,
    pub requested_tool_names: Vec<String>,
    pub result_handles: Vec<ResultHandle>,
    pub memory_query: Option<MemoryQuery>,
    pub confirmed_watermark: Option<ConfirmedWatermark>,
    pub capabilities: Option<ProviderCapabilities>,
    pub previous_plan_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_calibration: Option<PrefixUsageCalibration>,
    #[serde(default)]
    pub calibration_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_budget: Option<ContextWindowBudget>,
    #[serde(default)]
    pub shared_peer_tokens: u64,
    #[serde(default)]
    pub checkpoint_dehydrate: bool,
}

/// Output of a completed L3 context assembly pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextAssemblyOutcome {
    pub plan: PromptPlan,
    pub compaction_report: CompactionReport,
    pub summary_segment: Option<CanonicalSegment>,
    pub recalled_memory_ids: Vec<String>,
    pub loaded_tool_schemas: Vec<LoadedToolSchema>,
    pub verified_attachments: Vec<AttachmentRef>,
    pub budget_warnings: Vec<String>,
    pub effective_input_tokens: u64,
    pub used_prefix_calibration: bool,
    pub prefix_identity: PrefixCalibrationIdentity,
    #[serde(default)]
    pub dehydrated_images: Vec<DehydratedImageReceipt>,
}

pub(crate) fn validate_sha256_hex(sha256: &str) -> Result<(), ContextError> {
    if sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(ContextError::InvalidInput(format!(
            "invalid sha256 hex digest: '{sha256}'"
        )))
    }
}

pub(crate) fn require_non_empty(field: &str, value: &str) -> Result<String, ContextError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ContextError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn build_attachment_ref(
    id: &str,
    media_type: &str,
    uri: &str,
    trust_tier: TrustTier,
    label: Option<String>,
    bytes: &[u8],
) -> Result<AttachmentRef, ContextError> {
    let id = require_non_empty("attachment.id", id)?;
    let media_type = require_non_empty("attachment.media_type", media_type)?;
    let uri = require_non_empty("attachment.uri", uri)?;
    Ok(AttachmentRef {
        id,
        media_type,
        sha256: sha256_hex(bytes),
        byte_len: bytes.len() as u64,
        uri,
        trust_tier,
        label,
    })
}
