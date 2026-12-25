use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    MemoryEntry, MemoryError, MemoryQuery, MemoryRecallHit, MemoryScope, MemoryStore,
    SnapshotManifest, normalize_tags, snapshot,
};

const RECORD_DIGEST_DOMAIN: &[u8] = b"axon-memory/record/v1\0";

/// Append-only event variants persisted in a [`JsonlMemoryStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MemoryRecordEvent {
    EntryWritten {
        entry: MemoryEntry,
    },
    EntrySuperseded {
        old_entry_id: String,
        new_entry_id: String,
    },
}

/// Integrity-protected JSONL envelope for a single memory store event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub event: MemoryRecordEvent,
    pub record_sha256: String,
}

impl MemoryRecord {
    /// Creates a new [`MemoryRecord`] with a domain-separated SHA-256 digest.
    pub fn new(seq: u64, timestamp_ms: u64, event: MemoryRecordEvent) -> Result<Self, MemoryError> {
        let record_sha256 = compute_record_sha256(seq, timestamp_ms, &event)?;
        Ok(Self {
            seq,
            timestamp_ms,
            event,
            record_sha256,
        })
    }

    /// Recomputes and verifies `record_sha256` against the record fields.
    pub fn verify_digest(&self) -> Result<(), MemoryError> {
        let expected = compute_record_sha256(self.seq, self.timestamp_ms, &self.event)?;
        if self.record_sha256 != expected {
            return Err(MemoryError::DigestMismatch {
                seq: self.seq,
                expected,
                actual: self.record_sha256.clone(),
            });
        }
        Ok(())
    }
}

/// Summary returned after safely truncating an incomplete trailing JSONL line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailRecoveryReport {
    pub original_len_bytes: u64,
    pub truncated_to_bytes: u64,
    pub discarded_bytes: u64,
    pub recovered_records: usize,
}

/// Append-only JSONL implementation of [`MemoryStore`] with SHA-256 replay verification.
#[derive(Debug)]
pub struct JsonlMemoryStore {
    path: PathBuf,
    entries: BTreeMap<String, MemoryEntry>,
    record_count: usize,
    next_seq: u64,
}

impl JsonlMemoryStore {
    /// Opens and replays an existing store, or creates an empty JSONL file.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self, MemoryError> {
        let path = path.as_ref().to_path_buf();
        if path.exists() {
            return Self::open_replay(&path);
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| MemoryError::Io(err.to_string()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| MemoryError::Io(err.to_string()))?;
        file.sync_data()
            .map_err(|err| MemoryError::Io(err.to_string()))?;
        Ok(Self {
            path,
            entries: BTreeMap::new(),
            record_count: 0,
            next_seq: 1,
        })
    }

    /// Replays and verifies an existing JSONL memory store from disk.
    pub fn open_replay(path: impl AsRef<Path>) -> Result<Self, MemoryError> {
        let path = path.as_ref().to_path_buf();
        let bytes = fs::read(&path).map_err(|err| MemoryError::Io(err.to_string()))?;
        Self::replay_bytes(path, &bytes)
    }

    /// Truncates an unterminated trailing line after validating the prefix, then replays.
    pub fn recover_truncated_tail(
        path: impl AsRef<Path>,
    ) -> Result<(Self, TailRecoveryReport), MemoryError> {
        let path = path.as_ref().to_path_buf();
        let bytes = fs::read(&path).map_err(|err| MemoryError::Io(err.to_string()))?;
        let original_len_bytes = bytes.len() as u64;
        let truncated_to_bytes = if bytes.is_empty() || bytes.ends_with(b"\n") {
            original_len_bytes
        } else {
            bytes
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |idx| (idx + 1) as u64)
        };
        let store = Self::replay_bytes(path.clone(), &bytes[..truncated_to_bytes as usize])?;
        let discarded_bytes = original_len_bytes - truncated_to_bytes;
        if discarded_bytes > 0 {
            let file = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|err| MemoryError::Io(err.to_string()))?;
            file.set_len(truncated_to_bytes)
                .map_err(|err| MemoryError::Io(err.to_string()))?;
            file.sync_data()
                .map_err(|err| MemoryError::Io(err.to_string()))?;
        }
        let report = TailRecoveryReport {
            original_len_bytes,
            truncated_to_bytes,
            discarded_bytes,
            recovered_records: store.record_count,
        };
        Ok((store, report))
    }

    /// Returns the filesystem path backing this store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of committed JSONL records.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.record_count
    }

    /// Returns all entries in ID order, including superseded entries.
    #[must_use]
    pub fn list_all_entries(&self) -> Vec<&MemoryEntry> {
        self.entries.values().collect()
    }

    /// Exports a snapshot without modifying the JSONL log.
    pub fn export_snapshot(
        &self,
        path: impl AsRef<Path>,
        include_superseded: bool,
        created_at_ms: u64,
    ) -> Result<SnapshotManifest, MemoryError> {
        snapshot::export_memory_snapshot(self, path, include_superseded, created_at_ms)
    }

    fn replay_bytes(path: PathBuf, bytes: &[u8]) -> Result<Self, MemoryError> {
        let mut store = Self {
            path,
            entries: BTreeMap::new(),
            record_count: 0,
            next_seq: 1,
        };
        let mut offset: usize = 0;
        let mut line_number: usize = 0;
        while offset < bytes.len() {
            line_number += 1;
            let rest = &bytes[offset..];
            let Some(nl_rel) = rest.iter().position(|&b| b == b'\n') else {
                return Err(MemoryError::TruncatedTailLine {
                    line_number,
                    byte_offset: offset as u64,
                });
            };
            let line_bytes = rest[..nl_rel]
                .strip_suffix(b"\r")
                .unwrap_or(&rest[..nl_rel]);
            if line_bytes.is_empty() {
                return Err(MemoryError::CorruptedRecord {
                    line_number,
                    reason: "empty line in JSONL log".to_string(),
                });
            }
            let record: MemoryRecord =
                serde_json::from_slice(line_bytes).map_err(|err| MemoryError::CorruptedRecord {
                    line_number,
                    reason: err.to_string(),
                })?;
            if record.seq != store.next_seq {
                return Err(MemoryError::CorruptedRecord {
                    line_number,
                    reason: format!("expected seq {}, got {}", store.next_seq, record.seq),
                });
            }
            record.verify_digest()?;
            store.apply_event(record.event)?;
            store.next_seq += 1;
            store.record_count += 1;
            offset += nl_rel + 1;
        }
        Ok(store)
    }

    fn apply_event(&mut self, event: MemoryRecordEvent) -> Result<(), MemoryError> {
        match event {
            MemoryRecordEvent::EntryWritten { entry } => {
                entry.verify_integrity()?;
                if self.entries.contains_key(&entry.entry_id) {
                    return Err(MemoryError::DuplicateEntryId(entry.entry_id));
                }
                self.entries.insert(entry.entry_id.clone(), entry);
            }
            MemoryRecordEvent::EntrySuperseded {
                old_entry_id,
                new_entry_id,
            } => {
                if !self.entries.contains_key(&new_entry_id) {
                    return Err(MemoryError::EntryNotFound(new_entry_id));
                }
                let old = self
                    .entries
                    .get_mut(&old_entry_id)
                    .ok_or_else(|| MemoryError::EntryNotFound(old_entry_id.clone()))?;
                old.superseded_by = Some(new_entry_id);
            }
        }
        Ok(())
    }

    fn append_records(&self, records: &[MemoryRecord]) -> Result<(), MemoryError> {
        let mut buf = String::new();
        for record in records {
            let line = serde_json::to_string(record)
                .map_err(|err| MemoryError::Serialization(err.to_string()))?;
            buf.push_str(&line);
            buf.push('\n');
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|err| MemoryError::Io(err.to_string()))?;
        file.write_all(buf.as_bytes())
            .map_err(|err| MemoryError::Io(err.to_string()))?;
        file.sync_data()
            .map_err(|err| MemoryError::Io(err.to_string()))?;
        Ok(())
    }
}

impl MemoryStore for JsonlMemoryStore {
    fn write_entry(&mut self, entry: MemoryEntry, timestamp_ms: u64) -> Result<(), MemoryError> {
        entry.verify_integrity()?;
        if self.entries.contains_key(&entry.entry_id) {
            return Err(MemoryError::DuplicateEntryId(entry.entry_id));
        }
        let record = MemoryRecord::new(
            self.next_seq,
            timestamp_ms,
            MemoryRecordEvent::EntryWritten {
                entry: entry.clone(),
            },
        )?;
        self.append_records(&[record])?;
        self.entries.insert(entry.entry_id.clone(), entry);
        self.next_seq += 1;
        self.record_count += 1;
        Ok(())
    }

    fn supersede_entry(
        &mut self,
        old_id: &str,
        new_entry: MemoryEntry,
        timestamp_ms: u64,
    ) -> Result<(), MemoryError> {
        if !self.entries.contains_key(old_id) {
            return Err(MemoryError::EntryNotFound(old_id.to_string()));
        }
        new_entry.verify_integrity()?;
        if self.entries.contains_key(&new_entry.entry_id) {
            return Err(MemoryError::DuplicateEntryId(new_entry.entry_id));
        }
        let new_id = new_entry.entry_id.clone();
        let write_rec = MemoryRecord::new(
            self.next_seq,
            timestamp_ms,
            MemoryRecordEvent::EntryWritten {
                entry: new_entry.clone(),
            },
        )?;
        let supersede_rec = MemoryRecord::new(
            self.next_seq + 1,
            timestamp_ms,
            MemoryRecordEvent::EntrySuperseded {
                old_entry_id: old_id.to_string(),
                new_entry_id: new_id.clone(),
            },
        )?;
        self.append_records(&[write_rec, supersede_rec])?;
        self.entries.insert(new_id.clone(), new_entry);
        if let Some(old) = self.entries.get_mut(old_id) {
            old.superseded_by = Some(new_id);
        }
        self.next_seq += 2;
        self.record_count += 2;
        Ok(())
    }

    fn get_entry(&self, entry_id: &str) -> Option<&MemoryEntry> {
        self.entries.get(entry_id)
    }

    fn recall(&self, query: &MemoryQuery) -> Result<Vec<MemoryRecallHit>, MemoryError> {
        let terms = tokenize_query(&query.query);
        if terms.is_empty() {
            return Err(MemoryError::EmptyQuery);
        }
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let req_tags = normalize_tags(query.tags.clone());
        let mut scored: Vec<(u64, &MemoryEntry)> = self
            .entries
            .values()
            .filter(|e| matches_filters(e, query, &req_tags))
            .filter_map(|e| {
                let score = lexical_score(e, &terms);
                (score > 0).then_some((score, e))
            })
            .collect();
        scored.sort_by(|(sa, ea), (sb, eb)| {
            sb.cmp(sa)
                .then_with(|| {
                    eb.provenance
                        .recorded_at_ms
                        .cmp(&ea.provenance.recorded_at_ms)
                })
                .then_with(|| ea.entry_id.cmp(&eb.entry_id))
        });

        let mut hits = Vec::new();
        let mut total_bytes: usize = 0;
        for (score, entry) in scored {
            if hits.len() >= query.limit {
                break;
            }
            let entry_bytes = entry.content.len();
            if let Some(max_bytes) = query.max_total_bytes
                && total_bytes.saturating_add(entry_bytes) > max_bytes
            {
                continue;
            }
            total_bytes += entry_bytes;
            hits.push(MemoryRecallHit {
                entry: entry.clone(),
                score,
                fragment: entry.to_recall_fragment(),
            });
        }
        Ok(hits)
    }

    fn list_active(&self, scope: Option<MemoryScope>) -> Vec<&MemoryEntry> {
        self.entries
            .values()
            .filter(|e| e.superseded_by.is_none() && scope.is_none_or(|s| e.scope == s))
            .collect()
    }
}

fn compute_record_sha256(
    seq: u64,
    timestamp_ms: u64,
    event: &MemoryRecordEvent,
) -> Result<String, MemoryError> {
    let event_bytes =
        serde_json::to_vec(event).map_err(|err| MemoryError::Serialization(err.to_string()))?;
    let mut hash = Sha256::new();
    hash.update(RECORD_DIGEST_DOMAIN);
    hash.update(seq.to_be_bytes());
    hash.update(timestamp_ms.to_be_bytes());
    hash.update((event_bytes.len() as u64).to_be_bytes());
    hash.update(&event_bytes);
    Ok(format!("{:x}", hash.finalize()))
}

fn tokenize_query(raw: &str) -> Vec<String> {
    let mut terms: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|t| !t.is_empty())
        .collect();
    terms.sort();
    terms.dedup();
    terms
}

fn matches_filters(entry: &MemoryEntry, query: &MemoryQuery, req_tags: &[String]) -> bool {
    if !query.include_superseded && entry.superseded_by.is_some() {
        return false;
    }
    if let Some(scope) = query.scope
        && entry.scope != scope
    {
        return false;
    }
    if let Some(min_trust) = query.min_trust
        && entry.provenance.trust_tier < min_trust
    {
        return false;
    }
    req_tags
        .iter()
        .all(|rt| entry.provenance.tags.iter().any(|et| et == rt))
}

fn lexical_score(entry: &MemoryEntry, terms: &[String]) -> u64 {
    let topic_lower = entry.topic.to_lowercase();
    let content_lower = entry.content.to_lowercase();
    let mut score: u64 = 0;
    for term in terms {
        if topic_lower.contains(term.as_str()) {
            score += 3;
        }
        if entry
            .provenance
            .tags
            .iter()
            .any(|t| t.contains(term.as_str()))
        {
            score += 2;
        }
        if content_lower.contains(term.as_str()) {
            score += 1;
        }
    }
    score
}
