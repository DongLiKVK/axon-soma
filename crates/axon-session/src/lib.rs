#![forbid(unsafe_code)]

use std::cmp::Ordering;

use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, ProtocolVersion, ProviderUsageReceipt, SessionMode,
    ToolCallRequest, ToolCallResult,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod checkpoint;
mod ledger;
pub mod synoe_replay;
#[cfg(test)]
mod tests;

pub use checkpoint::*;
pub use ledger::{SessionLedger, SessionSnapshot, TailRecoveryReport};
pub use synoe_replay::*;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("session I/O error: {0}")]
    Io(String),
    #[error("session serialization error: {0}")]
    Serialization(String),
    #[error("invalid identifier: {0}")]
    InvalidIdentifier(String),
    #[error("truncated tail at line {line_number}, byte {byte_offset}")]
    TruncatedTailLine {
        line_number: usize,
        byte_offset: u64,
    },
    #[error("corrupted record at line {line_number}: {reason}")]
    CorruptedRecord { line_number: usize, reason: String },
    #[error("digest mismatch at sequence {seq}: expected {expected}, got {actual}")]
    DigestMismatch {
        seq: u64,
        expected: String,
        actual: String,
    },
    #[error("sequence out of order: expected {expected}, got {actual}")]
    SequenceOutOfOrder { expected: u64, actual: u64 },
    #[error("conflicting duplicate at sequence {seq}")]
    ConflictingDuplicate { seq: u64 },
    #[error("session ID mismatch: expected {expected}, got {actual}")]
    SessionIdMismatch { expected: String, actual: String },
    #[error("invalid session mode transition from {from:?} to {to:?}: {reason}")]
    InvalidModeTransition {
        from: SessionMode,
        to: SessionMode,
        reason: &'static str,
    },
    #[error("watermark regressed from turn {previous_turn} to {attempted_turn}")]
    WatermarkRegression {
        previous_turn: u64,
        attempted_turn: u64,
    },
    #[error("conflicting watermark at turn {turn_index}")]
    WatermarkConflict { turn_index: u64 },
    #[error("invalid watermark SHA-256 digest: {0}")]
    InvalidWatermarkDigest(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTerminalStatus {
    Succeeded,
    CancelledByUser,
    TimedOut,
    PersistError,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RolloutEvent {
    SessionStarted {
        protocol_version: ProtocolVersion,
        model_id: String,
        provider_id: String,
    },
    TurnAppended {
        turn_index: u64,
        segments: Vec<CanonicalSegment>,
    },
    ToolCallRecorded {
        turn_index: u64,
        request: ToolCallRequest,
    },
    ToolResultRecorded {
        turn_index: u64,
        result: ToolCallResult,
    },
    UsageRecorded {
        turn_index: u64,
        receipt: ProviderUsageReceipt,
    },
    WatermarkConfirmed {
        watermark: ConfirmedWatermark,
    },
    CompactionStarted {
        compaction_id: String,
        turn_index: u64,
        trigger_reason: String,
    },
    CompactionFinished {
        compaction_id: String,
        turn_index: u64,
        status: CompactionTerminalStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fold_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    ContextFolded {
        turn_index: u64,
        fold_id: String,
        replaced_segment_ids: Vec<String>,
        summary_segment: CanonicalSegment,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutRecord {
    pub seq: u64,
    pub session_id: String,
    pub timestamp_ms: u64,
    pub event: RolloutEvent,
    pub record_sha256: String,
}

impl RolloutRecord {
    pub fn new(
        seq: u64,
        session_id: String,
        timestamp_ms: u64,
        event: RolloutEvent,
    ) -> Result<Self, SessionError> {
        let record_sha256 = compute_record_sha256(seq, &session_id, timestamp_ms, &event)?;
        Ok(Self {
            seq,
            session_id,
            timestamp_ms,
            event,
            record_sha256,
        })
    }

    pub fn verify_digest(&self) -> Result<(), SessionError> {
        let expected =
            compute_record_sha256(self.seq, &self.session_id, self.timestamp_ms, &self.event)?;
        if self.record_sha256 != expected {
            return Err(SessionError::DigestMismatch {
                seq: self.seq,
                expected,
                actual: self.record_sha256.clone(),
            });
        }
        Ok(())
    }
}

/// Variable-length fields carry a big-endian u64 byte count after the domain separator
/// and their respective fixed-width integer fields.
pub fn compute_record_sha256(
    seq: u64,
    session_id: &str,
    timestamp_ms: u64,
    event: &RolloutEvent,
) -> Result<String, SessionError> {
    let event_bytes =
        serde_json::to_vec(event).map_err(|err| SessionError::Serialization(err.to_string()))?;
    let mut hash = Sha256::new();
    hash.update(b"axon-session/record/v1\0");
    hash.update(seq.to_be_bytes());
    hash.update((session_id.len() as u64).to_be_bytes());
    hash.update(session_id.as_bytes());
    hash.update(timestamp_ms.to_be_bytes());
    hash.update((event_bytes.len() as u64).to_be_bytes());
    hash.update(event_bytes);
    Ok(format!("{:x}", hash.finalize()))
}

#[must_use]
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn validate_mode_transition(
    from: SessionMode,
    to: SessionMode,
) -> Result<SessionMode, SessionError> {
    use SessionMode::{ColdStart, ResumedSession, WarmSession};

    match (from, to) {
        (ColdStart, _)
        | (WarmSession, WarmSession)
        | (ResumedSession, ResumedSession | WarmSession) => Ok(to),
        (WarmSession | ResumedSession, ColdStart) => Err(SessionError::InvalidModeTransition {
            from,
            to,
            reason: "an active session cannot return to a cold start",
        }),
        (WarmSession, ResumedSession) => Err(SessionError::InvalidModeTransition {
            from,
            to,
            reason: "a warm session cannot be resumed in place",
        }),
    }
}

/// Returns false only for an exact replay of the current watermark.
pub fn validate_watermark_advance(
    current: Option<&ConfirmedWatermark>,
    next: &ConfirmedWatermark,
) -> Result<bool, SessionError> {
    if !is_valid_sha256_hex(&next.prefix_sha256) {
        return Err(SessionError::InvalidWatermarkDigest(
            next.prefix_sha256.clone(),
        ));
    }
    let Some(prev) = current else {
        return Ok(true);
    };
    match next.turn_index.cmp(&prev.turn_index) {
        Ordering::Less => Err(SessionError::WatermarkRegression {
            previous_turn: prev.turn_index,
            attempted_turn: next.turn_index,
        }),
        Ordering::Equal if next == prev => Ok(false),
        Ordering::Equal => Err(SessionError::WatermarkConflict {
            turn_index: next.turn_index,
        }),
        Ordering::Greater => Ok(true),
    }
}
