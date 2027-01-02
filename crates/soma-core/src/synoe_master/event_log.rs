//! Per-run contiguous event log persisted under `<data_dir>/synoe_master/events/<run_id>.json`.
//!
//! Keeps internal contiguous `seq` (1,2,3...) strictly separate from external `source_seq`,
//! dedups exact replays, quarantines conflicting same-`event_id` or same-`source_seq` payloads,
//! and stages gap events without skipping.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use axon_protocol::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::goal_loop::atomic_write_json;
use crate::synoe_master::types::{MasterError, RunBinding, RunEventRecord};
use crate::synoe_master::validation::validate_run_id;

/// Per-run event log persisted to `<data_dir>/synoe_master/events/<run_id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEventLog {
    pub next_seq: u64,
    pub expected_source_seq: u64,
    pub events: Vec<RunEventRecord>,
    pub staged: BTreeMap<u64, RunEventRecord>,
    pub quarantined: Vec<RunEventRecord>,
    pub seen_event_ids: BTreeMap<String, (u64, String)>,
}

impl Default for RunEventLog {
    fn default() -> Self {
        Self {
            next_seq: 1,
            expected_source_seq: 1,
            events: Vec::new(),
            staged: BTreeMap::new(),
            quarantined: Vec::new(),
            seen_event_ids: BTreeMap::new(),
        }
    }
}

/// Outcome of ingesting a run event into the contiguous log.
#[derive(Debug, Clone, PartialEq)]
pub enum EventIngestOutcome {
    Appended { seq: u64, drained: usize },
    ExactReplay { seq: u64 },
    Quarantined { reason: String },
    Staged { source_seq: u64 },
}

/// Appends a run event enforcing contiguous `seq`, replay dedup, quarantine, and gap staging.
#[allow(clippy::too_many_arguments)]
pub fn ingest_event(
    events_dir: &Path,
    run_id: &str,
    event_id: &str,
    source_seq: u64,
    binding: RunBinding,
    event_type: &str,
    payload: Value,
    timestamp_sec: u64,
) -> Result<EventIngestOutcome, MasterError> {
    validate_run_id(run_id)?;
    let digest_input = serde_json::to_vec(&json!({
        "event_id": event_id,
        "source_seq": source_seq,
        "binding": binding,
        "event_type": event_type,
        "payload": payload,
    }))
    .map_err(|e| MasterError::Serialization(e.to_string()))?;
    let digest = sha256_hex(&digest_input);

    let path = events_dir.join(format!("{run_id}.json"));
    let mut log = load_log(&path)?;
    let is_local = source_seq == 0;
    let candidate = RunEventRecord {
        run_id: run_id.to_string(),
        event_id: event_id.to_string(),
        seq: 0,
        source_seq,
        binding,
        event_type: event_type.to_string(),
        payload,
        digest: digest.clone(),
        quarantined: false,
        quarantine_reason: None,
        timestamp_sec,
    };

    if let Some((prev_seq, prev_digest)) = log.seen_event_ids.get(event_id) {
        if prev_digest == &digest {
            return Ok(EventIngestOutcome::ExactReplay { seq: *prev_seq });
        }
        return quarantine(
            &path,
            &mut log,
            candidate,
            format!("event_id '{event_id}' replayed with conflicting content"),
        );
    }
    if !is_local {
        if let Some(existing) = log
            .events
            .iter()
            .find(|e| e.source_seq != 0 && e.source_seq == source_seq)
        {
            if existing.digest == digest {
                return Ok(EventIngestOutcome::ExactReplay { seq: existing.seq });
            }
            return quarantine(
                &path,
                &mut log,
                candidate,
                format!("source_seq {source_seq} conflict with different content"),
            );
        }
        if source_seq > log.expected_source_seq {
            log.staged.insert(source_seq, candidate);
            atomic_write_json(&path, &log).map_err(|e| MasterError::Io(e.to_string()))?;
            return Ok(EventIngestOutcome::Staged { source_seq });
        }
    }

    let seq = log.next_seq;
    log.next_seq = log.next_seq.saturating_add(1);
    if !is_local {
        log.expected_source_seq = log.expected_source_seq.max(source_seq.saturating_add(1));
    }
    let mut appended = candidate;
    appended.seq = seq;
    log.seen_event_ids
        .insert(event_id.to_string(), (seq, digest));
    log.events.push(appended);

    let mut drained = 0usize;
    if !is_local {
        while let Some(mut next_ev) = log.staged.remove(&log.expected_source_seq) {
            let next_seq = log.next_seq;
            log.next_seq = log.next_seq.saturating_add(1);
            log.expected_source_seq = log.expected_source_seq.saturating_add(1);
            next_ev.seq = next_seq;
            log.seen_event_ids
                .insert(next_ev.event_id.clone(), (next_seq, next_ev.digest.clone()));
            log.events.push(next_ev);
            drained += 1;
        }
    }
    atomic_write_json(&path, &log).map_err(|e| MasterError::Io(e.to_string()))?;
    Ok(EventIngestOutcome::Appended { seq, drained })
}

/// Reads committed run events strictly after `since_seq`.
pub fn read_events_since(
    events_dir: &Path,
    run_id: &str,
    since_seq: u64,
) -> Result<Vec<RunEventRecord>, MasterError> {
    validate_run_id(run_id)?;
    let log = load_log(&events_dir.join(format!("{run_id}.json")))?;
    Ok(log
        .events
        .into_iter()
        .filter(|e| e.seq > since_seq)
        .collect())
}

/// Reads quarantined events for auditing and tests.
pub fn read_quarantined(
    events_dir: &Path,
    run_id: &str,
) -> Result<Vec<RunEventRecord>, MasterError> {
    validate_run_id(run_id)?;
    let log = load_log(&events_dir.join(format!("{run_id}.json")))?;
    Ok(log.quarantined)
}

fn load_log(path: &Path) -> Result<RunEventLog, MasterError> {
    if !path.exists() {
        return Ok(RunEventLog::default());
    }
    let raw = fs::read_to_string(path).map_err(|e| MasterError::Io(e.to_string()))?;
    serde_json::from_str(&raw).map_err(|e| MasterError::Serialization(e.to_string()))
}

fn quarantine(
    path: &Path,
    log: &mut RunEventLog,
    mut record: RunEventRecord,
    reason: String,
) -> Result<EventIngestOutcome, MasterError> {
    record.quarantined = true;
    record.quarantine_reason = Some(reason.clone());
    log.quarantined.push(record);
    atomic_write_json(path, log).map_err(|e| MasterError::Io(e.to_string()))?;
    Ok(EventIngestOutcome::Quarantined { reason })
}
