#![forbid(unsafe_code)]

use axon_protocol::{AttributedFragment, SegmentKind, TrustTier, sha256_hex};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod evolver;
mod snapshot;
mod store;
#[cfg(test)]
mod tests;

pub use evolver::*;
pub use snapshot::*;
pub use store::*;

/// Errors produced by `axon-memory` validation, persistence, replay, and recall.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MemoryError {
    #[error("memory I/O error: {0}")]
    Io(String),
    #[error("memory serialization error: {0}")]
    Serialization(String),
    #[error("invalid memory entry: {0}")]
    InvalidEntry(String),
    #[error("recall query must not be empty")]
    EmptyQuery,
    #[error("corrupted memory record at line {line_number}: {reason}")]
    CorruptedRecord { line_number: usize, reason: String },
    #[error("truncated tail line at line {line_number}, byte offset {byte_offset}")]
    TruncatedTailLine {
        line_number: usize,
        byte_offset: u64,
    },
    #[error("digest mismatch at sequence {seq}: expected {expected}, got {actual}")]
    DigestMismatch {
        seq: u64,
        expected: String,
        actual: String,
    },
    #[error("duplicate memory entry id: {0}")]
    DuplicateEntryId(String),
    #[error("memory entry not found: {0}")]
    EntryNotFound(String),
    #[error("snapshot corrupted: {0}")]
    SnapshotCorrupted(String),
}

/// Visibility scope of a persisted memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Project,
    User,
    SessionArchive,
}

/// Attribution and trust metadata attached to a [`MemoryEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryProvenance {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub recorded_at_ms: u64,
    pub trust_tier: TrustTier,
    pub verified: bool,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Immutable, content-addressed memory entry with optional supersession link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub entry_id: String,
    pub topic: String,
    pub scope: MemoryScope,
    pub content: String,
    pub content_sha256: String,
    pub provenance: MemoryProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

impl MemoryEntry {
    /// Validates, normalizes, and content-hashes a new [`MemoryEntry`].
    pub fn new(
        entry_id: impl Into<String>,
        topic: impl Into<String>,
        scope: MemoryScope,
        content: impl Into<String>,
        mut provenance: MemoryProvenance,
    ) -> Result<Self, MemoryError> {
        let entry_id = require_non_empty("entry_id", &entry_id.into())?;
        let topic = require_non_empty("topic", &topic.into())?;
        let content = content.into().replace("\r\n", "\n");
        if content.trim().is_empty() {
            return Err(MemoryError::InvalidEntry(
                "content must not be empty".to_string(),
            ));
        }
        provenance.source = require_non_empty("provenance.source", &provenance.source)?;
        provenance.tags = normalize_tags(provenance.tags);
        let content_sha256 = sha256_hex(content.as_bytes());
        Ok(Self {
            entry_id,
            topic,
            scope,
            content,
            content_sha256,
            provenance,
            superseded_by: None,
        })
    }

    /// Verifies required fields and recomputes `content_sha256`.
    pub fn verify_integrity(&self) -> Result<(), MemoryError> {
        require_non_empty("entry_id", &self.entry_id)?;
        require_non_empty("topic", &self.topic)?;
        require_non_empty("content", &self.content)?;
        require_non_empty("provenance.source", &self.provenance.source)?;
        let expected = sha256_hex(self.content.as_bytes());
        if self.content_sha256 != expected {
            return Err(MemoryError::InvalidEntry(format!(
                "content_sha256 mismatch for '{}': expected {expected}, got {}",
                self.entry_id, self.content_sha256
            )));
        }
        Ok(())
    }

    /// Projects this entry into a [`SegmentKind::MemoryRecall`] fragment without promoting trust.
    #[must_use]
    pub fn to_recall_fragment(&self) -> AttributedFragment {
        AttributedFragment {
            id: self.entry_id.clone(),
            kind: SegmentKind::MemoryRecall,
            trust_tier: self.provenance.trust_tier,
            source: format!("memory:{}:{}", self.topic, self.provenance.source),
            content: self.content.clone(),
            token_estimate: Some((self.content.chars().count() as u64).div_ceil(4)),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            attachments: Vec::new(),
        }
    }
}

/// Filter, ranking, and budget parameters for [`MemoryStore::recall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryQuery {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<MemoryScope>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_trust: Option<TrustTier>,
    #[serde(default)]
    pub include_superseded: bool,
    pub limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_bytes: Option<usize>,
}

/// Ranked recall result paired with its attributed prompt fragment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecallHit {
    pub entry: MemoryEntry,
    pub score: u64,
    pub fragment: AttributedFragment,
}

/// Clean-room persistence and recall interface for `MemKernel v1.1.0`.
pub trait MemoryStore: std::fmt::Debug {
    fn write_entry(&mut self, entry: MemoryEntry, timestamp_ms: u64) -> Result<(), MemoryError>;
    fn supersede_entry(
        &mut self,
        old_id: &str,
        new_entry: MemoryEntry,
        timestamp_ms: u64,
    ) -> Result<(), MemoryError>;
    fn get_entry(&self, entry_id: &str) -> Option<&MemoryEntry>;
    fn recall(&self, query: &MemoryQuery) -> Result<Vec<MemoryRecallHit>, MemoryError>;
    fn list_active(&self, scope: Option<MemoryScope>) -> Vec<&MemoryEntry>;
}

fn require_non_empty(field: &str, raw: &str) -> Result<String, MemoryError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MemoryError::InvalidEntry(format!(
            "{field} must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = tags
        .into_iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}
