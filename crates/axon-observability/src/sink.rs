use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::{
    ObservabilityError, RolloutAuditExport, SpineDecisionRecord, TraceEventKind, TraceLevel,
    TraceRecord, validate_session_id,
};

/// Vendor-neutral trace sink interface for session recording and rollout export.
pub trait TraceSink: std::fmt::Debug {
    /// Emits a new integrity-protected [`TraceRecord`].
    fn emit(
        &mut self,
        level: TraceLevel,
        timestamp_ms: u64,
        event: TraceEventKind,
    ) -> Result<TraceRecord, ObservabilityError>;

    /// Returns all records captured in this sink.
    fn records(&self) -> &[TraceRecord];

    /// Returns the session identifier bound to this sink.
    fn session_id(&self) -> &str;

    /// Builds a deterministic [`RolloutAuditExport`] from all recorded events.
    fn export_rollout_audit(&self) -> Result<RolloutAuditExport, ObservabilityError> {
        RolloutAuditExport::from_records(self.session_id(), self.records())
    }
}

/// In-memory [`TraceSink`] for deterministic tests and ephemeral sessions.
#[derive(Debug, Clone)]
pub struct MemoryTraceSink {
    session_id: String,
    records: Vec<TraceRecord>,
}

impl MemoryTraceSink {
    /// Creates a new empty [`MemoryTraceSink`].
    pub fn new(session_id: impl Into<String>) -> Result<Self, ObservabilityError> {
        let session_id = session_id.into();
        validate_session_id(&session_id)?;
        Ok(Self {
            session_id,
            records: Vec::new(),
        })
    }
}

impl TraceSink for MemoryTraceSink {
    fn emit(
        &mut self,
        level: TraceLevel,
        timestamp_ms: u64,
        event: TraceEventKind,
    ) -> Result<TraceRecord, ObservabilityError> {
        let seq = self.records.len() as u64;
        let record = TraceRecord::new(seq, &self.session_id, timestamp_ms, level, event)?;
        self.records.push(record.clone());
        Ok(record)
    }

    fn records(&self) -> &[TraceRecord] {
        &self.records
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// Append-only, `sync_data()`-durable JSONL [`TraceSink`] with strict replay verification.
#[derive(Debug)]
pub struct JsonlTraceSink {
    path: PathBuf,
    session_id: String,
    file: File,
    records: Vec<TraceRecord>,
}

impl JsonlTraceSink {
    /// Creates a new JSONL trace file at `path`; fails if the file already exists.
    pub fn create_new(
        path: impl AsRef<Path>,
        session_id: impl Into<String>,
    ) -> Result<Self, ObservabilityError> {
        let session_id = session_id.into();
        validate_session_id(&session_id)?;
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|err| ObservabilityError::Io(err.to_string()))?;
        Ok(Self {
            path,
            session_id,
            file,
            records: Vec::new(),
        })
    }

    /// Replays and verifies an existing JSONL trace file, then opens it for appending.
    pub fn open_replay(path: impl AsRef<Path>) -> Result<Self, ObservabilityError> {
        let path = path.as_ref().to_path_buf();
        let raw = fs::read(&path).map_err(|err| ObservabilityError::Io(err.to_string()))?;
        if raw.is_empty() {
            return Err(ObservabilityError::InvalidField(
                "cannot replay empty JSONL trace file".to_string(),
            ));
        }

        let mut records = Vec::new();
        let mut session_id: Option<String> = None;
        let mut offset: u64 = 0;

        for (idx, chunk) in raw.split_inclusive(|b| *b == b'\n').enumerate() {
            let line_number = idx + 1;
            let Some(without_lf) = chunk.strip_suffix(b"\n") else {
                return Err(ObservabilityError::TruncatedTailLine {
                    line_number,
                    byte_offset: offset,
                });
            };
            let trimmed = without_lf.strip_suffix(b"\r").unwrap_or(without_lf);
            let line = std::str::from_utf8(trimmed).map_err(|err| {
                ObservabilityError::CorruptedRecord {
                    line_number,
                    reason: format!("invalid UTF-8: {err}"),
                }
            })?;
            let record: TraceRecord =
                serde_json::from_str(line).map_err(|err| ObservabilityError::CorruptedRecord {
                    line_number,
                    reason: err.to_string(),
                })?;
            record.verify_digest()?;

            let expected_seq = records.len() as u64;
            if record.seq != expected_seq {
                return Err(ObservabilityError::CorruptedRecord {
                    line_number,
                    reason: format!("expected seq {expected_seq}, found {}", record.seq),
                });
            }
            match &session_id {
                Some(existing) if existing != &record.session_id => {
                    return Err(ObservabilityError::CorruptedRecord {
                        line_number,
                        reason: format!(
                            "session_id mismatch: expected '{existing}', found '{}'",
                            record.session_id
                        ),
                    });
                }
                None => {
                    validate_session_id(&record.session_id)?;
                    session_id = Some(record.session_id.clone());
                }
                _ => {}
            }

            records.push(record);
            offset += chunk.len() as u64;
        }

        let session_id = session_id.ok_or_else(|| {
            ObservabilityError::InvalidField("no trace records found in JSONL file".to_string())
        })?;
        let file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|err| ObservabilityError::Io(err.to_string()))?;

        Ok(Self {
            path,
            session_id,
            file,
            records,
        })
    }

    /// Returns the filesystem path of the underlying JSONL file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl TraceSink for JsonlTraceSink {
    fn emit(
        &mut self,
        level: TraceLevel,
        timestamp_ms: u64,
        event: TraceEventKind,
    ) -> Result<TraceRecord, ObservabilityError> {
        let seq = self.records.len() as u64;
        let record = TraceRecord::new(seq, &self.session_id, timestamp_ms, level, event)?;
        let mut line = serde_json::to_string(&record)
            .map_err(|err| ObservabilityError::Serialization(err.to_string()))?;
        line.push('\n');
        self.file
            .write_all(line.as_bytes())
            .map_err(|err| ObservabilityError::Io(err.to_string()))?;
        self.file
            .sync_data()
            .map_err(|err| ObservabilityError::Io(err.to_string()))?;
        self.records.push(record.clone());
        Ok(record)
    }

    fn records(&self) -> &[TraceRecord] {
        &self.records
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// Append-only, `sync_data()`-durable JSONL log for [`SpineDecisionRecord`] entries.
#[derive(Debug)]
pub struct JsonlSpineDecisionsLog {
    path: PathBuf,
    session_id: String,
    file: File,
    records: Vec<SpineDecisionRecord>,
}

impl JsonlSpineDecisionsLog {
    /// Opens an existing spine decisions JSONL log (replaying its records) or creates a new one.
    pub fn open_or_create(
        path: impl AsRef<Path>,
        session_id: impl Into<String>,
    ) -> Result<Self, ObservabilityError> {
        let session_id = session_id.into();
        validate_session_id(&session_id)?;
        let path = path.as_ref().to_path_buf();

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| ObservabilityError::Io(err.to_string()))?;
        }

        let mut records = Vec::new();
        if path.exists() {
            let raw = fs::read(&path).map_err(|err| ObservabilityError::Io(err.to_string()))?;
            let mut offset: u64 = 0;

            for (idx, chunk) in raw.split_inclusive(|b| *b == b'\n').enumerate() {
                let line_number = idx + 1;
                let Some(without_lf) = chunk.strip_suffix(b"\n") else {
                    return Err(ObservabilityError::TruncatedTailLine {
                        line_number,
                        byte_offset: offset,
                    });
                };
                let trimmed = without_lf.strip_suffix(b"\r").unwrap_or(without_lf);
                let line = std::str::from_utf8(trimmed).map_err(|err| {
                    ObservabilityError::CorruptedRecord {
                        line_number,
                        reason: format!("invalid UTF-8: {err}"),
                    }
                })?;
                let record: SpineDecisionRecord = serde_json::from_str(line).map_err(|err| {
                    ObservabilityError::CorruptedRecord {
                        line_number,
                        reason: err.to_string(),
                    }
                })?;
                if record.session_id != session_id {
                    return Err(ObservabilityError::CorruptedRecord {
                        line_number,
                        reason: format!(
                            "session_id mismatch: expected '{session_id}', found '{}'",
                            record.session_id
                        ),
                    });
                }
                records.push(record);
                offset += chunk.len() as u64;
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| ObservabilityError::Io(err.to_string()))?;

        Ok(Self {
            path,
            session_id,
            file,
            records,
        })
    }

    /// Appends a [`SpineDecisionRecord`] durably to the JSONL log.
    pub fn append(
        &mut self,
        mut record: SpineDecisionRecord,
    ) -> Result<SpineDecisionRecord, ObservabilityError> {
        if record.session_id.trim().is_empty() {
            record.session_id = self.session_id.clone();
        } else if record.session_id != self.session_id {
            return Err(ObservabilityError::InvalidField(format!(
                "session_id mismatch: expected '{}', found '{}'",
                self.session_id, record.session_id
            )));
        }
        record.seq = self.records.len() as u64;

        let mut line = serde_json::to_string(&record)
            .map_err(|err| ObservabilityError::Serialization(err.to_string()))?;
        line.push('\n');
        self.file
            .write_all(line.as_bytes())
            .map_err(|err| ObservabilityError::Io(err.to_string()))?;
        self.file
            .sync_data()
            .map_err(|err| ObservabilityError::Io(err.to_string()))?;
        self.records.push(record.clone());
        Ok(record)
    }

    /// Returns all committed spine decision records in append order.
    #[must_use]
    pub fn records(&self) -> &[SpineDecisionRecord] {
        &self.records
    }

    /// Returns the filesystem path of the underlying JSONL file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the session identifier bound to this log.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}
