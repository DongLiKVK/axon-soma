use std::collections::{BTreeMap, BTreeSet};

use axon_memory::{
    CandidateLesson, EvolutionExtractionReport, MemoryEntry, MemoryProvenance, MemoryQuery,
    MemoryRecallHit, MemoryStore, PromotionReport, RegressionGateCase, RegressionGateVerdict,
    RollbackReport, TrajectoryEventKind, TrajectoryOutcomeEvent,
};
use axon_protocol::TrustTier;
use axon_session::RolloutEvent;
use serde::{Deserialize, Serialize};

use super::SessionBridge;
use super::session_ops::validate_session_id;
use crate::{SomaError, WriteMemoryRequest};

/// Request payload for explicit or session-end trajectory reflection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReflectionRequest {
    #[serde(default)]
    pub additional_events: Vec<TrajectoryOutcomeEvent>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Outcome of distilling a session's failure/retry events into candidate lessons.
///
/// Reflection NEVER writes directly to long-term [`MemoryStore`]; candidates must
/// pass the deterministic regression gate with anti-elevation checks before promotion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReflectionReport {
    pub session_id: String,
    pub extracted_from_rollout: usize,
    pub additional_events_count: usize,
    pub extraction: EvolutionExtractionReport,
    #[serde(default)]
    pub candidates: Vec<CandidateLesson>,
    pub promoted_to_long_term_memory: bool,
}

/// Request payload for promoting a distilled candidate lesson into long-term memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteCandidateRequest {
    pub candidate_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_trust_tier: Option<TrustTier>,
    #[serde(default)]
    pub regression_cases: Vec<RegressionGateCase>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Request payload for rolling back a previously promoted evolved memory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackCandidateRequest {
    pub candidate_id: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

struct PendingFailure {
    seq: u64,
    turn_index: u64,
    timestamp_ms: u64,
    tool_name: String,
    error_code: String,
    error_signature: String,
    event_index: usize,
}

impl SessionBridge {
    /// Writes a durable memory entry into the shared JSONL store.
    pub fn write_memory(&self, req: WriteMemoryRequest) -> Result<MemoryEntry, SomaError> {
        let provenance = MemoryProvenance {
            source: req.source,
            session_id: req.session_id,
            recorded_at_ms: req.recorded_at_ms,
            trust_tier: req.trust_tier,
            verified: req.verified,
            tags: req.tags,
        };
        let entry = MemoryEntry::new(req.entry_id, req.topic, req.scope, req.content, provenance)?;
        self.memory
            .write()
            .write_entry(entry.clone(), req.recorded_at_ms)?;
        Ok(entry)
    }

    /// Recalls matching memory entries strictly as `SegmentKind::MemoryRecall`.
    pub fn recall_memory(&self, query: &MemoryQuery) -> Result<Vec<MemoryRecallHit>, SomaError> {
        Ok(self.memory.read().recall(query)?)
    }

    /// Buffers a structured failure/retry trajectory event on an active session.
    pub fn record_session_trajectory_event(
        &self,
        session_id: &str,
        event: TrajectoryOutcomeEvent,
    ) -> Result<(), SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let mut sessions = self.sessions.write();
        let active = sessions
            .get_mut(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        active.trajectory_events.push(event);
        Ok(())
    }

    /// Distills failed tool calls, retries, and buffered trajectory events for `session_id`
    /// into deduplicated `candidate` lessons inside [`axon_memory::TrajectoryEvolver`].
    ///
    /// Strictly preserves `TrustTier` (never elevates to `User`) and never mutates the
    /// long-term [`MemoryStore`].
    pub fn reflect_session_trajectory(
        &self,
        session_id: &str,
        req: SessionReflectionRequest,
    ) -> Result<SessionReflectionReport, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;

        let (rollout_events, buffered_events) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let extracted = extract_rollout_trajectory_events(session_id, active.ledger.records());
            (extracted, active.trajectory_events.clone())
        };

        let extracted_from_rollout = rollout_events.len();
        let additional_events_count = buffered_events.len() + req.additional_events.len();

        let mut all_events = Vec::with_capacity(extracted_from_rollout + additional_events_count);
        all_events.extend(rollout_events);
        all_events.extend(buffered_events);
        all_events.extend(req.additional_events);

        let (extraction, candidates) = {
            let mut evolver = self.evolver.write();
            let extraction = evolver.ingest_events(&all_events, req.timestamp_ms)?;
            let touched: BTreeSet<&str> = extraction
                .candidate_ids
                .iter()
                .map(String::as_str)
                .collect();
            let candidates = evolver
                .candidates()
                .into_iter()
                .filter(|c| {
                    touched.contains(c.candidate_id.as_str())
                        || c.evidence.iter().any(|ev| ev.session_id == session_id)
                })
                .cloned()
                .collect();
            (extraction, candidates)
        };

        Ok(SessionReflectionReport {
            session_id: session_id.to_string(),
            extracted_from_rollout,
            additional_events_count,
            extraction,
            candidates,
            promoted_to_long_term_memory: false,
        })
    }

    /// Session-end convenience wrapper that distills buffered and rollout failure/retry events
    /// into candidate lessons without promoting them to long-term memory.
    pub fn finalize_session_reflection(
        &self,
        session_id: &str,
        timestamp_ms: u64,
    ) -> Result<SessionReflectionReport, SomaError> {
        self.reflect_session_trajectory(
            session_id,
            SessionReflectionRequest {
                additional_events: Vec::new(),
                timestamp_ms,
            },
        )
    }

    /// Lists all candidate lessons currently tracked by the offline trajectory evolver.
    #[must_use]
    pub fn list_evolved_candidates(&self) -> Vec<CandidateLesson> {
        self.evolver
            .read()
            .candidates()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Fetches a single candidate lesson by ID.
    #[must_use]
    pub fn get_evolved_candidate(&self, candidate_id: &str) -> Option<CandidateLesson> {
        self.evolver.read().get_candidate(candidate_id).cloned()
    }

    /// Read-only deterministic regression gate evaluation against the active memory store.
    pub fn evaluate_evolved_candidate_gate(
        &self,
        candidate_id: &str,
        target_trust_tier: TrustTier,
        regression_cases: &[RegressionGateCase],
    ) -> Result<RegressionGateVerdict, SomaError> {
        let evolver = self.evolver.read();
        let memory = self.memory.read();
        Ok(evolver.evaluate_regression_gate(
            candidate_id,
            &*memory,
            target_trust_tier,
            regression_cases,
        )?)
    }

    /// Promotes a candidate lesson into long-term memory ONLY when the deterministic
    /// regression gate and strict `TrustTier` anti-elevation policy both pass.
    pub fn promote_evolved_candidate(
        &self,
        req: PromoteCandidateRequest,
    ) -> Result<PromotionReport, SomaError> {
        let mut evolver = self.evolver.write();
        let mut memory = self.memory.write();
        let target_tier = match req.target_trust_tier {
            Some(tier) => tier,
            None => {
                let cand = evolver.get_candidate(&req.candidate_id).ok_or_else(|| {
                    SomaError::SessionNotFound(format!("candidate not found: {}", req.candidate_id))
                })?;
                cand.source_trust_tier.min(cand.max_allowed_trust_tier)
            }
        };
        let report = evolver.promote_candidate(
            &req.candidate_id,
            &mut *memory,
            target_tier,
            &req.regression_cases,
            req.timestamp_ms,
        )?;
        drop(memory);
        drop(evolver);
        self.emit(crate::BridgeEvent::MemoryCandidateUpdated {
            session_id: "*".to_string(),
            candidate_id: req.candidate_id,
            status: "promoted".to_string(),
        });
        Ok(report)
    }

    /// Rolls back a previously promoted evolved lesson via `supersede_entry`.
    pub fn rollback_evolved_candidate(
        &self,
        req: RollbackCandidateRequest,
    ) -> Result<RollbackReport, SomaError> {
        let mut evolver = self.evolver.write();
        let mut memory = self.memory.write();
        let report = evolver.rollback_promoted(
            &req.candidate_id,
            &mut *memory,
            &req.reason,
            req.timestamp_ms,
        )?;
        drop(memory);
        drop(evolver);
        self.emit(crate::BridgeEvent::MemoryCandidateUpdated {
            session_id: "*".to_string(),
            candidate_id: req.candidate_id,
            status: "rolled_back".to_string(),
        });
        Ok(report)
    }

    /// Returns the active auto-memory recall configuration.
    #[must_use]
    pub fn auto_memory_recall_config(&self) -> crate::AutoMemoryRecallConfig {
        self.auto_memory_recall.read().clone()
    }

    /// Updates auto-memory recall settings (clamped to `max_hits <= 4`, `max_bytes <= 2048`).
    pub fn set_auto_memory_recall_config(&self, cfg: crate::AutoMemoryRecallConfig) {
        *self.auto_memory_recall.write() = crate::AutoMemoryRecallConfig {
            enabled: cfg.enabled,
            max_hits: cfg
                .max_hits
                .clamp(1, crate::config::DEFAULT_AUTO_MEMORY_MAX_HITS),
            max_bytes: cfg
                .max_bytes
                .clamp(128, crate::config::DEFAULT_AUTO_MEMORY_MAX_BYTES),
        };
    }

    /// Recalls verified, non-superseded memory entries strictly bounded by `max_hits` and `max_bytes`.
    pub(super) fn auto_recall_verified_memories(&self, query_text: &str) -> Vec<MemoryRecallHit> {
        let cfg = self.auto_memory_recall.read().clone();
        if !cfg.enabled {
            return Vec::new();
        }
        let trimmed = query_text.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let max_hits = cfg
            .max_hits
            .clamp(1, crate::config::DEFAULT_AUTO_MEMORY_MAX_HITS);
        let max_bytes = cfg
            .max_bytes
            .clamp(128, crate::config::DEFAULT_AUTO_MEMORY_MAX_BYTES);
        let query = MemoryQuery {
            query: trimmed.chars().take(256).collect(),
            scope: None,
            tags: Vec::new(),
            min_trust: None,
            include_superseded: false,
            limit: max_hits.saturating_mul(4).max(8),
            max_total_bytes: None,
        };
        let Ok(hits) = self.memory.read().recall(&query) else {
            return Vec::new();
        };
        let mut selected = Vec::new();
        let mut used_bytes = 0usize;
        for hit in hits {
            if selected.len() >= max_hits {
                break;
            }
            if !hit.entry.provenance.verified || hit.entry.superseded_by.is_some() {
                continue;
            }
            let entry_len = hit.entry.content.len();
            if used_bytes.saturating_add(entry_len) > max_bytes {
                if selected.is_empty() && max_bytes >= 32 {
                    let mut end = max_bytes;
                    while end > 0 && !hit.entry.content.is_char_boundary(end) {
                        end -= 1;
                    }
                    let mut truncated = hit;
                    truncated.entry.content.truncate(end);
                    selected.push(truncated);
                }
                break;
            }
            used_bytes = used_bytes.saturating_add(entry_len);
            selected.push(hit);
        }
        selected
    }
}

fn extract_rollout_trajectory_events(
    session_id: &str,
    records: &[axon_session::RolloutRecord],
) -> Vec<TrajectoryOutcomeEvent> {
    let mut events = Vec::new();
    let mut pending_by_tool: BTreeMap<String, Vec<PendingFailure>> = BTreeMap::new();

    for rec in records {
        let RolloutEvent::ToolResultRecorded { turn_index, result } = &rec.event else {
            continue;
        };

        if !result.ok {
            let raw_err = result
                .error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    result
                        .output
                        .get("preview")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("tool execution failed");
            let (kind, error_code) = classify_tool_failure(raw_err);
            let error_signature = summarize_error_signature(raw_err);
            let event_index = events.len();
            events.push(TrajectoryOutcomeEvent {
                event_id: format!("rollout:{session_id}:{}:{}", rec.seq, result.call_id),
                session_id: session_id.to_string(),
                turn_index: *turn_index,
                timestamp_ms: rec.timestamp_ms,
                kind,
                tool_name: Some(result.tool_name.clone()),
                error_code: error_code.to_string(),
                error_signature: error_signature.clone(),
                resolution_hint: None,
                source_trust_tier: TrustTier::Tool,
                evidence_ref: format!("session:{session_id}/seq:{}", rec.seq),
                tags: vec![
                    "rollout_reflection".to_string(),
                    format!("tool:{}", result.tool_name.to_ascii_lowercase()),
                ],
            });
            pending_by_tool
                .entry(result.tool_name.to_ascii_lowercase())
                .or_default()
                .push(PendingFailure {
                    seq: rec.seq,
                    turn_index: *turn_index,
                    timestamp_ms: rec.timestamp_ms,
                    tool_name: result.tool_name.clone(),
                    error_code: error_code.to_string(),
                    error_signature,
                    event_index,
                });
        } else if let Some(failures) =
            pending_by_tool.remove(&result.tool_name.to_ascii_lowercase())
        {
            let hint = format!(
                "retried '{}' successfully at seq {} (call_id={})",
                result.tool_name, rec.seq, result.call_id
            );
            for pf in failures {
                if let Some(failed_ev) = events.get_mut(pf.event_index)
                    && failed_ev.resolution_hint.is_none()
                {
                    failed_ev.resolution_hint = Some(hint.clone());
                }
                events.push(TrajectoryOutcomeEvent {
                    event_id: format!(
                        "rollout-recovery:{session_id}:{}:{}:{}",
                        pf.seq, rec.seq, result.call_id
                    ),
                    session_id: session_id.to_string(),
                    turn_index: pf.turn_index.max(*turn_index),
                    timestamp_ms: pf.timestamp_ms.max(rec.timestamp_ms),
                    kind: TrajectoryEventKind::RetryRecovered,
                    tool_name: Some(pf.tool_name),
                    error_code: pf.error_code,
                    error_signature: pf.error_signature,
                    resolution_hint: Some(hint.clone()),
                    source_trust_tier: TrustTier::Tool,
                    evidence_ref: format!(
                        "session:{session_id}/seq:{}-recovered-at-{}",
                        pf.seq, rec.seq
                    ),
                    tags: vec![
                        "rollout_reflection".to_string(),
                        "retry_recovered".to_string(),
                    ],
                });
            }
        }
    }

    events
}

fn classify_tool_failure(message: &str) -> (TrajectoryEventKind, &'static str) {
    let lower = message.to_ascii_lowercase();
    if lower.contains("rejected by user")
        || lower.contains("policy")
        || lower.contains("denied by hook")
        || lower.contains("forbidden")
        || lower.contains("blocked")
    {
        (TrajectoryEventKind::PolicyDenied, "policy_denied")
    } else if lower.contains("permission denied") || lower.contains("access denied") {
        (TrajectoryEventKind::ToolFailure, "permission_denied")
    } else if lower.contains("not found") || lower.contains("no such file") {
        (TrajectoryEventKind::ToolFailure, "not_found")
    } else if lower.contains("timed out") || lower.contains("timeout") {
        (TrajectoryEventKind::ToolFailure, "timeout")
    } else if lower.contains("invalid argument")
        || lower.contains("invalid request")
        || lower.contains("missing required")
        || lower.contains("requires non-empty")
    {
        (TrajectoryEventKind::ToolFailure, "invalid_arguments")
    } else {
        (TrajectoryEventKind::ToolFailure, "tool_execution_failed")
    }
}

fn summarize_error_signature(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or(raw).trim();
    let compact = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = compact.chars().take(160).collect();
    if truncated.is_empty() {
        "tool execution failed".to_string()
    } else {
        truncated
    }
}
