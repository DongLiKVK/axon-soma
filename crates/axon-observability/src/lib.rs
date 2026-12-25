#![forbid(unsafe_code)]

//! L1 vendor-neutral JSONL trace and rollout audit sink.

mod sink;

#[cfg(test)]
mod tests;

pub use sink::*;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use axon_protocol::{
    ExecDecision, ProbeObservation, ProviderUsageReceipt, SessionMode, UsageProvenance,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

const RECORD_DIGEST_DOMAIN: &[u8] = b"axon-observability/record/v1\0";
const EXPORT_DIGEST_DOMAIN: &[u8] = b"axon-observability/rollout-export/v1\0";

/// Errors returned by trace recording, JSONL replay, and rollout audit export.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ObservabilityError {
    #[error("observability I/O error: {0}")]
    Io(String),

    #[error("observability serialization error: {0}")]
    Serialization(String),

    #[error("invalid observability field: {0}")]
    InvalidField(String),

    #[error("corrupted trace record at line {line_number}: {reason}")]
    CorruptedRecord { line_number: usize, reason: String },

    #[error("truncated tail line {line_number} at byte offset {byte_offset}")]
    TruncatedTailLine {
        line_number: usize,
        byte_offset: u64,
    },

    #[error("trace digest mismatch at seq {seq}: expected {expected}, actual {actual}")]
    DigestMismatch {
        seq: u64,
        expected: String,
        actual: String,
    },

    #[error("provenance audit violation: {reason}")]
    ProvenanceAuditViolation { reason: String },
}

/// Severity level for a trace record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceLevel {
    Debug,
    Info,
    Warn,
    Error,
}

/// Structured trace event payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TraceEventKind {
    PromptCompiled {
        plan_id: Uuid,
        session_mode: SessionMode,
        prefix_sha256: String,
        prefix_bytes: u64,
        compile_duration_us: u64,
        reused: bool,
    },
    LatencyMeasured {
        operation: String,
        duration_ms: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    CapabilityProbed {
        provider_id: String,
        model_id: String,
        observation: ProbeObservation,
    },
    UsageObserved {
        provider_id: String,
        model_id: String,
        request_id: Uuid,
        receipt: ProviderUsageReceipt,
    },
    CompactionExecuted {
        turn_index: u64,
        segments_before: usize,
        segments_after: usize,
        prefix_preserved: bool,
    },
    PolicyEvaluated {
        tool_name: String,
        decision: ExecDecision,
    },
    Custom {
        name: String,
        fields: BTreeMap<String, serde_json::Value>,
    },
}

/// Single integrity-protected trace record in a session stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceRecord {
    pub seq: u64,
    pub session_id: String,
    pub timestamp_ms: u64,
    pub level: TraceLevel,
    pub event: TraceEventKind,
    pub record_sha256: String,
}

impl TraceRecord {
    /// Creates a new [`TraceRecord`] and computes its domain-separated SHA-256 digest.
    pub fn new(
        seq: u64,
        session_id: impl Into<String>,
        timestamp_ms: u64,
        level: TraceLevel,
        event: TraceEventKind,
    ) -> Result<Self, ObservabilityError> {
        let session_id = session_id.into();
        validate_session_id(&session_id)?;
        let record_sha256 = compute_trace_sha256(seq, &session_id, timestamp_ms, level, &event)?;
        Ok(Self {
            seq,
            session_id,
            timestamp_ms,
            level,
            event,
            record_sha256,
        })
    }

    /// Recomputes and verifies the record digest against `self.record_sha256`.
    pub fn verify_digest(&self) -> Result<(), ObservabilityError> {
        let expected = compute_trace_sha256(
            self.seq,
            &self.session_id,
            self.timestamp_ms,
            self.level,
            &self.event,
        )?;
        if expected != self.record_sha256 {
            return Err(ObservabilityError::DigestMismatch {
                seq: self.seq,
                expected,
                actual: self.record_sha256.clone(),
            });
        }
        Ok(())
    }
}

/// Computes the domain-separated, length-prefixed SHA-256 digest of a trace record.
pub fn compute_trace_sha256(
    seq: u64,
    session_id: &str,
    timestamp_ms: u64,
    level: TraceLevel,
    event: &TraceEventKind,
) -> Result<String, ObservabilityError> {
    let level_json = serde_json::to_vec(&level)
        .map_err(|err| ObservabilityError::Serialization(err.to_string()))?;
    let event_json = serde_json::to_vec(event)
        .map_err(|err| ObservabilityError::Serialization(err.to_string()))?;

    let mut hasher = Sha256::new();
    hasher.update(RECORD_DIGEST_DOMAIN);
    update_len_prefixed(&mut hasher, &seq.to_be_bytes());
    update_len_prefixed(&mut hasher, session_id.as_bytes());
    update_len_prefixed(&mut hasher, &timestamp_ms.to_be_bytes());
    update_len_prefixed(&mut hasher, &level_json);
    update_len_prefixed(&mut hasher, &event_json);
    Ok(hex_encode(&hasher.finalize()))
}

/// Aggregated latency distribution for one named operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencySummary {
    pub operation: String,
    pub count: usize,
    pub ok_count: usize,
    pub error_count: usize,
    pub min_ms: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
}

/// Token usage totals for a single [`UsageProvenance`] bucket.
///
/// Missing fields remain `None` rather than coercing to `0`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceBucketSummary {
    pub receipt_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
}

impl ProvenanceBucketSummary {
    fn accumulate(&mut self, receipt: &ProviderUsageReceipt) {
        self.receipt_count += 1;
        add_opt(&mut self.total_input_tokens, receipt.total_input_tokens);
        add_opt(&mut self.cached_input_tokens, receipt.cached_input_tokens);
        add_opt(
            &mut self.uncached_input_tokens,
            receipt.uncached_input_tokens,
        );
        add_opt(
            &mut self.cache_creation_input_tokens,
            receipt.cache_creation_input_tokens,
        );
        add_opt(&mut self.output_tokens, receipt.output_tokens);
    }
}

/// Strict separation of usage totals across real, simulated, and estimated provenance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceAuditSummary {
    pub real_provider: ProvenanceBucketSummary,
    pub simulated_mock: ProvenanceBucketSummary,
    pub estimated_unavailable: ProvenanceBucketSummary,
}

impl ProvenanceAuditSummary {
    /// Validates and records a [`ProviderUsageReceipt`] into its strict provenance bucket.
    pub fn record_receipt(
        &mut self,
        receipt: &ProviderUsageReceipt,
    ) -> Result<(), ObservabilityError> {
        if receipt.provenance == UsageProvenance::RealProviderReceipt
            && let Some(raw_source) = &receipt.raw_source
        {
            let lower = raw_source.to_ascii_lowercase();
            for forbidden in ["mock", "simulated", "estimated"] {
                if lower.contains(forbidden) {
                    return Err(ObservabilityError::ProvenanceAuditViolation {
                        reason: format!(
                            "real_provider_receipt has spoofed raw_source '{raw_source}' matching '{forbidden}'"
                        ),
                    });
                }
            }
        }

        match receipt.provenance {
            UsageProvenance::RealProviderReceipt => self.real_provider.accumulate(receipt),
            UsageProvenance::SimulatedMockServer => self.simulated_mock.accumulate(receipt),
            UsageProvenance::EstimatedUnavailable => self.estimated_unavailable.accumulate(receipt),
        }
        Ok(())
    }
}

/// Deterministic rollout audit export computed from a session's trace records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutAuditExport {
    pub session_id: String,
    pub record_count: usize,
    pub latency_summaries: Vec<LatencySummary>,
    pub provenance_audit: ProvenanceAuditSummary,
    pub capability_observations: Vec<ProbeObservation>,
    pub export_sha256: String,
}

#[derive(Serialize)]
struct RolloutAuditPayload<'a> {
    session_id: &'a str,
    record_count: usize,
    latency_summaries: &'a [LatencySummary],
    provenance_audit: &'a ProvenanceAuditSummary,
    capability_observations: &'a [ProbeObservation],
}

impl RolloutAuditExport {
    /// Builds a deterministic [`RolloutAuditExport`] from trace records.
    pub fn from_records(
        session_id: &str,
        records: &[TraceRecord],
    ) -> Result<Self, ObservabilityError> {
        validate_session_id(session_id)?;

        let mut latency_groups: BTreeMap<String, (Vec<u64>, usize, usize)> = BTreeMap::new();
        let mut provenance_audit = ProvenanceAuditSummary::default();
        let mut capability_observations = Vec::new();

        for record in records {
            match &record.event {
                TraceEventKind::LatencyMeasured {
                    operation,
                    duration_ms,
                    ok,
                    ..
                } => {
                    let entry = latency_groups
                        .entry(operation.clone())
                        .or_insert_with(|| (Vec::new(), 0, 0));
                    entry.0.push(*duration_ms);
                    if *ok {
                        entry.1 += 1;
                    } else {
                        entry.2 += 1;
                    }
                }
                TraceEventKind::UsageObserved { receipt, .. } => {
                    provenance_audit.record_receipt(receipt)?;
                }
                TraceEventKind::CapabilityProbed { observation, .. } => {
                    capability_observations.push(observation.clone());
                }
                _ => {}
            }
        }

        let latency_summaries = latency_groups
            .into_iter()
            .map(|(operation, (mut samples, ok_count, error_count))| {
                samples.sort_unstable();
                LatencySummary {
                    operation,
                    count: samples.len(),
                    ok_count,
                    error_count,
                    min_ms: samples[0],
                    p50_ms: nearest_rank(&samples, 50),
                    p95_ms: nearest_rank(&samples, 95),
                    max_ms: samples[samples.len() - 1],
                }
            })
            .collect::<Vec<_>>();

        let payload = RolloutAuditPayload {
            session_id,
            record_count: records.len(),
            latency_summaries: &latency_summaries,
            provenance_audit: &provenance_audit,
            capability_observations: &capability_observations,
        };
        let payload_json = serde_json::to_vec(&payload)
            .map_err(|err| ObservabilityError::Serialization(err.to_string()))?;

        let mut hasher = Sha256::new();
        hasher.update(EXPORT_DIGEST_DOMAIN);
        update_len_prefixed(&mut hasher, &payload_json);
        let export_sha256 = hex_encode(&hasher.finalize());

        Ok(Self {
            session_id: session_id.to_string(),
            record_count: records.len(),
            latency_summaries,
            provenance_audit,
            capability_observations,
            export_sha256,
        })
    }
}

pub(crate) fn validate_session_id(session_id: &str) -> Result<(), ObservabilityError> {
    if session_id.trim().is_empty() {
        return Err(ObservabilityError::InvalidField(
            "session_id must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn nearest_rank(sorted: &[u64], percentile: usize) -> u64 {
    let idx = (sorted.len() * percentile)
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn add_opt(acc: &mut Option<u64>, val: Option<u64>) {
    if let Some(v) = val {
        *acc = Some(acc.unwrap_or(0).saturating_add(v));
    }
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
