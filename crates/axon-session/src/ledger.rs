use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use axon_protocol::{ConfirmedWatermark, ProtocolVersion, SessionMode};
use serde::{Deserialize, Serialize};

use crate::{
    CompactionTerminalStatus, RolloutEvent, RolloutRecord, SessionError, validate_mode_transition,
    validate_watermark_advance,
};

/// Materialized summary of a session ledger's current state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub protocol_version: ProtocolVersion,
    pub model_id: String,
    pub provider_id: String,
    pub mode: SessionMode,
    pub last_seq: u64,
    pub confirmed_watermark: Option<ConfirmedWatermark>,
    pub record_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_compaction_id: Option<String>,
}

/// Summary returned after safely truncating a partial tail line and replaying the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailRecoveryReport {
    pub original_len_bytes: u64,
    pub truncated_to_bytes: u64,
    pub discarded_bytes: u64,
    pub recovered_records: usize,
}

/// Append-only JSONL session rollout ledger with SHA-256 integrity and replay validation.
#[derive(Debug)]
pub struct SessionLedger {
    path: PathBuf,
    snapshot: SessionSnapshot,
    records: Vec<RolloutRecord>,
    digests: BTreeMap<u64, String>,
}

impl SessionLedger {
    /// Creates a new session ledger file in [`SessionMode::ColdStart`] with a `seq = 1`
    /// [`RolloutEvent::SessionStarted`] record.
    pub fn create_new(
        path: impl AsRef<Path>,
        session_id: impl Into<String>,
        protocol_version: ProtocolVersion,
        model_id: impl Into<String>,
        provider_id: impl Into<String>,
        timestamp_ms: u64,
    ) -> Result<Self, SessionError> {
        let session_id = validate_non_empty_identifier("session_id", session_id.into())?;
        let model_id = validate_non_empty_identifier("model_id", model_id.into())?;
        let provider_id = validate_non_empty_identifier("provider_id", provider_id.into())?;

        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| SessionError::Io(err.to_string()))?;
        }

        let record = RolloutRecord::new(
            1,
            session_id.clone(),
            timestamp_ms,
            RolloutEvent::SessionStarted {
                protocol_version,
                model_id: model_id.clone(),
                provider_id: provider_id.clone(),
            },
        )?;

        let mut line = serde_json::to_string(&record)
            .map_err(|err| SessionError::Serialization(err.to_string()))?;
        line.push('\n');

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|err| SessionError::Io(err.to_string()))?;
        file.write_all(line.as_bytes())
            .map_err(|err| SessionError::Io(err.to_string()))?;
        file.sync_data()
            .map_err(|err| SessionError::Io(err.to_string()))?;

        let mut digests = BTreeMap::new();
        digests.insert(record.seq, record.record_sha256.clone());

        Ok(Self {
            path,
            snapshot: SessionSnapshot {
                session_id,
                protocol_version,
                model_id,
                provider_id,
                mode: SessionMode::ColdStart,
                active_compaction_id: None,
                last_seq: 1,
                confirmed_watermark: None,
                record_count: 1,
            },
            records: vec![record],
            digests,
        })
    }

    /// Returns the materialized [`SessionSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> &SessionSnapshot {
        &self.snapshot
    }

    /// Returns all committed rollout records in sequence order.
    #[must_use]
    pub fn records(&self) -> &[RolloutRecord] {
        &self.records
    }

    /// Returns the filesystem path backing this ledger.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the current [`SessionMode`].
    #[must_use]
    pub fn mode(&self) -> SessionMode {
        self.snapshot.mode
    }

    /// Returns the latest confirmed watermark, if any.
    #[must_use]
    pub fn confirmed_watermark(&self) -> Option<&ConfirmedWatermark> {
        self.snapshot.confirmed_watermark.as_ref()
    }

    #[must_use]
    pub fn has_open_compaction(&self) -> bool {
        self.snapshot.active_compaction_id.is_some()
    }

    #[must_use]
    pub fn active_compaction_id(&self) -> Option<&str> {
        self.snapshot.active_compaction_id.as_deref()
    }

    fn track_compaction(&mut self, event: &RolloutEvent) {
        match event {
            RolloutEvent::CompactionStarted { compaction_id, .. } => {
                self.snapshot.active_compaction_id = Some(compaction_id.clone());
            }
            RolloutEvent::CompactionFinished { compaction_id, .. }
                if self.active_compaction_id() == Some(compaction_id.as_str()) =>
            {
                self.snapshot.active_compaction_id = None;
            }
            _ => {}
        }
    }

    /// Records a terminal outcome, closing only the matching active compaction.
    pub fn append_compaction_closure(
        &mut self,
        timestamp_ms: u64,
        compaction_id: impl Into<String>,
        turn_index: u64,
        status: CompactionTerminalStatus,
        fold_id: Option<String>,
        detail: Option<String>,
    ) -> Result<RolloutRecord, SessionError> {
        self.append_event(
            timestamp_ms,
            RolloutEvent::CompactionFinished {
                compaction_id: compaction_id.into(),
                turn_index,
                status,
                fold_id,
                detail,
            },
        )
    }

    /// Validates, durably appends, and applies a new rollout event.
    pub fn append_event(
        &mut self,
        timestamp_ms: u64,
        event: RolloutEvent,
    ) -> Result<RolloutRecord, SessionError> {
        if matches!(event, RolloutEvent::SessionStarted { .. }) {
            return Err(SessionError::CorruptedRecord {
                line_number: self.records.len() + 1,
                reason: "duplicate SessionStarted event is not allowed after seq 1".to_string(),
            });
        }

        let watermark_update = match &event {
            RolloutEvent::WatermarkConfirmed { watermark } => {
                let advanced = validate_watermark_advance(
                    self.snapshot.confirmed_watermark.as_ref(),
                    watermark,
                )?;
                validate_mode_transition(self.snapshot.mode, SessionMode::WarmSession)?;
                if advanced {
                    Some(watermark.clone())
                } else {
                    None
                }
            }
            _ => None,
        };

        let seq =
            self.snapshot
                .last_seq
                .checked_add(1)
                .ok_or_else(|| SessionError::CorruptedRecord {
                    line_number: self.records.len() + 1,
                    reason: "sequence number overflow".to_string(),
                })?;

        let record =
            RolloutRecord::new(seq, self.snapshot.session_id.clone(), timestamp_ms, event)?;

        let mut line = serde_json::to_string(&record)
            .map_err(|err| SessionError::Serialization(err.to_string()))?;
        line.push('\n');

        let mut file = OpenOptions::new()
            .append(true)
            .open(&self.path)
            .map_err(|err| SessionError::Io(err.to_string()))?;
        file.write_all(line.as_bytes())
            .map_err(|err| SessionError::Io(err.to_string()))?;
        file.sync_data()
            .map_err(|err| SessionError::Io(err.to_string()))?;

        if let Some(watermark) = watermark_update {
            self.snapshot.confirmed_watermark = Some(watermark);
            self.snapshot.mode = SessionMode::WarmSession;
        }
        self.track_compaction(&record.event);
        self.digests
            .insert(record.seq, record.record_sha256.clone());
        self.records.push(record.clone());
        self.snapshot.last_seq = seq;
        self.snapshot.record_count = self.records.len();

        Ok(record)
    }

    /// Applies a replayed record in memory with digest, sequence, duplicate, and watermark checks.
    ///
    /// Returns `Ok(true)` if the record was newly applied, or `Ok(false)` for an exact idempotent
    /// duplicate.
    pub fn apply_replay_record(&mut self, rec: RolloutRecord) -> Result<bool, SessionError> {
        rec.verify_digest()?;

        if rec.session_id != self.snapshot.session_id {
            return Err(SessionError::SessionIdMismatch {
                expected: self.snapshot.session_id.clone(),
                actual: rec.session_id,
            });
        }

        let expected_seq =
            self.snapshot
                .last_seq
                .checked_add(1)
                .ok_or_else(|| SessionError::CorruptedRecord {
                    line_number: self.records.len() + 1,
                    reason: "sequence number overflow".to_string(),
                })?;

        if rec.seq == 0 {
            return Err(SessionError::SequenceOutOfOrder {
                expected: expected_seq,
                actual: 0,
            });
        }

        if rec.seq <= self.snapshot.last_seq {
            if self.digests.get(&rec.seq) == Some(&rec.record_sha256) {
                return Ok(false);
            }
            return Err(SessionError::ConflictingDuplicate { seq: rec.seq });
        }

        if rec.seq != expected_seq {
            return Err(SessionError::SequenceOutOfOrder {
                expected: expected_seq,
                actual: rec.seq,
            });
        }

        let watermark_update = match &rec.event {
            RolloutEvent::SessionStarted { .. } => {
                return Err(SessionError::CorruptedRecord {
                    line_number: self.records.len() + 1,
                    reason: "unexpected SessionStarted event after seq 1".to_string(),
                });
            }
            RolloutEvent::WatermarkConfirmed { watermark } => {
                if validate_watermark_advance(
                    self.snapshot.confirmed_watermark.as_ref(),
                    watermark,
                )? {
                    Some(watermark.clone())
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some(watermark) = watermark_update {
            self.snapshot.confirmed_watermark = Some(watermark);
        }
        self.track_compaction(&rec.event);
        self.digests.insert(rec.seq, rec.record_sha256.clone());
        self.snapshot.last_seq = rec.seq;
        self.records.push(rec);
        self.snapshot.record_count = self.records.len();

        Ok(true)
    }

    /// Forks this ledger into a brand new session containing only the history up to
    /// `target_turn` (inclusive).
    ///
    /// The `SessionStarted` record is re-created as `seq = 1` for `new_session_id`; every
    /// subsequent record whose associated turn is `<= target_turn` is re-appended through
    /// [`SessionLedger::append_event`], which recomputes `seq`, `session_id`, SHA-256 digests,
    /// the confirmed watermark, and the session snapshot. Records are copied in order and the
    /// scan stops at the first record belonging to a turn greater than `target_turn`.
    ///
    /// `self` and its backing file are never modified.
    pub fn fork_up_to_turn(
        &self,
        target_turn: u64,
        new_session_id: &str,
        new_ledger_path: PathBuf,
    ) -> Result<SessionLedger, SessionError> {
        let new_session_id =
            validate_non_empty_identifier("session_id", new_session_id.to_string())?;
        validate_safe_session_id(&new_session_id)?;

        if new_ledger_path == self.path {
            return Err(SessionError::InvalidIdentifier(
                "fork target path must differ from the original ledger path".to_string(),
            ));
        }

        let started_at_ms = self.records.first().map_or(0, |record| record.timestamp_ms);
        let mut forked = SessionLedger::create_new(
            &new_ledger_path,
            new_session_id,
            self.snapshot.protocol_version,
            self.snapshot.model_id.clone(),
            self.snapshot.provider_id.clone(),
            started_at_ms,
        )?;

        for record in self.records.iter().skip(1) {
            let Some(turn_index) = event_turn_index(&record.event) else {
                continue;
            };
            if turn_index > target_turn {
                break;
            }
            forked.append_event(record.timestamp_ms, record.event.clone())?;
        }

        Ok(forked)
    }

    /// Opens and replays an existing session ledger, transitioning to [`SessionMode::ResumedSession`].
    pub fn open_replay(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path = path.as_ref().to_path_buf();
        let bytes = fs::read(&path).map_err(|err| SessionError::Io(err.to_string()))?;

        if bytes.is_empty() {
            return Err(SessionError::CorruptedRecord {
                line_number: 1,
                reason: "empty session ledger".to_string(),
            });
        }

        if bytes.last() != Some(&b'\n') {
            let newline_count = bytes.iter().filter(|&&b| b == b'\n').count();
            let line_number = newline_count + 1;
            let byte_offset = bytes
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |idx| (idx + 1) as u64);
            return Err(SessionError::TruncatedTailLine {
                line_number,
                byte_offset,
            });
        }

        let content = &bytes[..bytes.len() - 1];
        let mut parsed_records = Vec::new();
        for (idx, raw_line) in content.split(|&b| b == b'\n').enumerate() {
            let line_number = idx + 1;
            let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let line_str =
                std::str::from_utf8(raw_line).map_err(|err| SessionError::CorruptedRecord {
                    line_number,
                    reason: format!("invalid UTF-8: {err}"),
                })?;
            if line_str.trim().is_empty() {
                return Err(SessionError::CorruptedRecord {
                    line_number,
                    reason: "empty line in session ledger".to_string(),
                });
            }
            let record: RolloutRecord =
                serde_json::from_str(line_str).map_err(|err| SessionError::CorruptedRecord {
                    line_number,
                    reason: format!("invalid JSON record: {err}"),
                })?;
            parsed_records.push(record);
        }

        let mut records_iter = parsed_records.into_iter();
        let first = records_iter
            .next()
            .ok_or_else(|| SessionError::CorruptedRecord {
                line_number: 1,
                reason: "empty session ledger".to_string(),
            })?;

        first.verify_digest()?;
        if first.seq != 1 {
            return Err(SessionError::SequenceOutOfOrder {
                expected: 1,
                actual: first.seq,
            });
        }

        let (protocol_version, model_id, provider_id) = match &first.event {
            RolloutEvent::SessionStarted {
                protocol_version,
                model_id,
                provider_id,
            } => (*protocol_version, model_id.clone(), provider_id.clone()),
            _ => {
                return Err(SessionError::CorruptedRecord {
                    line_number: 1,
                    reason: "first record must be SessionStarted".to_string(),
                });
            }
        };

        let session_id = validate_non_empty_identifier("session_id", first.session_id.clone())?;
        let model_id = validate_non_empty_identifier("model_id", model_id)?;
        let provider_id = validate_non_empty_identifier("provider_id", provider_id)?;

        validate_mode_transition(SessionMode::ColdStart, SessionMode::ResumedSession)?;

        let mut digests = BTreeMap::new();
        digests.insert(first.seq, first.record_sha256.clone());

        let mut ledger = Self {
            path,
            snapshot: SessionSnapshot {
                session_id,
                protocol_version,
                model_id,
                provider_id,
                mode: SessionMode::ResumedSession,
                active_compaction_id: None,
                last_seq: 1,
                confirmed_watermark: None,
                record_count: 1,
            },
            records: vec![first],
            digests,
        };

        for record in records_iter {
            ledger.apply_replay_record(record)?;
        }

        Ok(ledger)
    }

    /// Safely truncates an incomplete trailing line (if present), syncs the file, and verifies the
    /// remaining ledger via [`SessionLedger::open_replay`].
    pub fn recover_truncated_tail(
        path: impl AsRef<Path>,
    ) -> Result<TailRecoveryReport, SessionError> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|err| SessionError::Io(err.to_string()))?;
        let original_len_bytes = bytes.len() as u64;

        let truncated_to_bytes = if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
            let new_len = bytes
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |idx| (idx + 1) as u64);
            let file = OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(|err| SessionError::Io(err.to_string()))?;
            file.set_len(new_len)
                .map_err(|err| SessionError::Io(err.to_string()))?;
            file.sync_data()
                .map_err(|err| SessionError::Io(err.to_string()))?;
            new_len
        } else {
            original_len_bytes
        };

        let ledger = Self::open_replay(path)?;
        Ok(TailRecoveryReport {
            original_len_bytes,
            truncated_to_bytes,
            discarded_bytes: original_len_bytes.saturating_sub(truncated_to_bytes),
            recovered_records: ledger.records().len(),
        })
    }
}

fn validate_non_empty_identifier(label: &str, value: String) -> Result<String, SessionError> {
    if value.trim().is_empty() {
        return Err(SessionError::InvalidIdentifier(format!(
            "{label} must not be empty or whitespace"
        )));
    }
    Ok(value)
}

fn validate_safe_session_id(value: &str) -> Result<(), SessionError> {
    if value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains("..")
        || value.contains('\0')
    {
        return Err(SessionError::InvalidIdentifier(format!(
            "session_id must be a single safe path component: {value}"
        )));
    }
    Ok(())
}

/// Returns the turn a rollout event belongs to, or `None` when it has no turn association.
fn event_turn_index(event: &RolloutEvent) -> Option<u64> {
    match event {
        RolloutEvent::SessionStarted { .. } => None,
        RolloutEvent::TurnAppended { turn_index, .. }
        | RolloutEvent::ToolCallRecorded { turn_index, .. }
        | RolloutEvent::ToolResultRecorded { turn_index, .. }
        | RolloutEvent::UsageRecorded { turn_index, .. }
        | RolloutEvent::CompactionStarted { turn_index, .. }
        | RolloutEvent::CompactionFinished { turn_index, .. }
        | RolloutEvent::ContextFolded { turn_index, .. } => Some(*turn_index),
        RolloutEvent::WatermarkConfirmed { watermark } => Some(watermark.turn_index),
    }
}
