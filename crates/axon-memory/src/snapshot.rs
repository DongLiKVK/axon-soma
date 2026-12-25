use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{JsonlMemoryStore, MemoryEntry, MemoryError, MemoryScope, MemoryStore};

pub const SNAPSHOT_MAGIC: &[u8; 8] = b"AXMEMSNP";
pub const SNAPSHOT_FOOTER_MAGIC: &[u8; 4] = b"ENDS";
pub const SNAPSHOT_VERSION: u16 = 1;
const HEADER_LEN: usize = 24;
const FOOTER_LEN: usize = 48;
const FRAME_KIND_ENTRY: u8 = 1;
const FRAME_DOMAIN: &[u8] = b"axon-memory/snapshot-frame/v1\0";
const FOOTER_DOMAIN: &[u8] = b"axon-memory/snapshot-footer/v1\0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotTocEntry {
    pub frame_index: u32,
    pub entry_id: String,
    pub topic: String,
    pub scope: MemoryScope,
    pub byte_offset: u64,
    pub payload_len: u32,
    pub frame_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotToc {
    pub format_version: u16,
    pub created_at_ms: u64,
    pub entry_count: u32,
    pub entries: Vec<SnapshotTocEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub format_version: u16,
    pub created_at_ms: u64,
    pub entry_count: u32,
    pub file_bytes: u64,
    pub footer_sha256: String,
    pub toc: SnapshotToc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotImportReport {
    pub manifest: SnapshotManifest,
    pub imported_count: usize,
    pub skipped_duplicate_count: usize,
}

fn manifest(toc: SnapshotToc, file_bytes: usize, footer_sha256: String) -> SnapshotManifest {
    SnapshotManifest {
        format_version: toc.format_version,
        created_at_ms: toc.created_at_ms,
        entry_count: toc.entry_count,
        file_bytes: file_bytes as u64,
        footer_sha256,
        toc,
    }
}

// The frame slice includes the kind and big-endian length, but not the digest.
fn frame_digest(index: u32, frame: &[u8]) -> sha2::digest::Output<Sha256> {
    Sha256::new()
        .chain_update(FRAME_DOMAIN)
        .chain_update(index.to_be_bytes())
        .chain_update(frame)
        .finalize()
}

// Hash through the TOC offset and length fields of the footer.
fn footer_digest(prefix: &[u8]) -> sha2::digest::Output<Sha256> {
    Sha256::new()
        .chain_update(FOOTER_DOMAIN)
        .chain_update(prefix)
        .finalize()
}

fn io_error(err: io::Error) -> MemoryError {
    MemoryError::Io(err.to_string())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".axon-{}-{id}.tmp", std::process::id()));
        if temp == path {
            continue;
        }
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    // std::fs::rename also requests replacement of existing files on Windows.
    let result = result.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn encoded_len(len: usize) -> Result<u32, MemoryError> {
    u32::try_from(len).map_err(|_| MemoryError::Serialization("snapshot length exceeds u32".into()))
}

/// Writes a v1 snapshot in the supplied entry order.
pub fn export_entries_snapshot(
    path: impl AsRef<Path>,
    entries: &[&MemoryEntry],
    created_at_ms: u64,
) -> Result<SnapshotManifest, MemoryError> {
    let mut toc = SnapshotToc {
        format_version: SNAPSHOT_VERSION,
        created_at_ms,
        entry_count: encoded_len(entries.len())?,
        entries: Vec::with_capacity(entries.len()),
    };
    let mut bytes = Vec::new();
    bytes.extend_from_slice(SNAPSHOT_MAGIC);
    bytes.extend_from_slice(&SNAPSHOT_VERSION.to_be_bytes());
    bytes.extend_from_slice(&0u16.to_be_bytes());
    bytes.extend_from_slice(&created_at_ms.to_be_bytes());
    bytes.extend_from_slice(&toc.entry_count.to_be_bytes());

    let mut ids = HashSet::new();
    for (frame_index, entry) in (0..toc.entry_count).zip(entries) {
        entry.verify_integrity()?;
        if !ids.insert(&entry.entry_id) {
            return Err(MemoryError::DuplicateEntryId(entry.entry_id.clone()));
        }
        let payload =
            serde_json::to_vec(entry).map_err(|err| MemoryError::Serialization(err.to_string()))?;
        let payload_len = encoded_len(payload.len())?;
        let start = bytes.len();
        bytes.push(FRAME_KIND_ENTRY);
        bytes.extend_from_slice(&payload_len.to_be_bytes());
        bytes.extend_from_slice(&payload);
        let digest = frame_digest(frame_index, &bytes[start..]);
        bytes.extend_from_slice(&digest);
        toc.entries.push(SnapshotTocEntry {
            frame_index,
            entry_id: entry.entry_id.clone(),
            topic: entry.topic.clone(),
            scope: entry.scope,
            byte_offset: start as u64,
            payload_len,
            frame_sha256: format!("{digest:x}"),
        });
    }
    let toc_offset = bytes.len();
    serde_json::to_writer(&mut bytes, &toc)
        .map_err(|err| MemoryError::Serialization(err.to_string()))?;
    let toc_len = encoded_len(bytes.len() - toc_offset)?;
    bytes.extend_from_slice(&(toc_offset as u64).to_be_bytes());
    bytes.extend_from_slice(&toc_len.to_be_bytes());
    let digest = footer_digest(&bytes);
    bytes.extend_from_slice(&digest);
    bytes.extend_from_slice(SNAPSHOT_FOOTER_MAGIC);
    atomic_write(path.as_ref(), &bytes).map_err(io_error)?;
    Ok(manifest(toc, bytes.len(), format!("{digest:x}")))
}

/// Exports active entries or the full store, ordered by entry ID.
pub fn export_memory_snapshot(
    store: &JsonlMemoryStore,
    path: impl AsRef<Path>,
    include_superseded: bool,
    created_at_ms: u64,
) -> Result<SnapshotManifest, MemoryError> {
    let entries = if include_superseded {
        store.list_all_entries()
    } else {
        store.list_active(None)
    };
    export_entries_snapshot(path, &entries, created_at_ms)
}

fn corrupt(reason: impl ToString) -> MemoryError {
    MemoryError::SnapshotCorrupted(reason.to_string())
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], MemoryError> {
    let (field, rest) = input
        .split_first_chunk::<N>()
        .ok_or_else(|| corrupt("short field"))?;
    *input = rest;
    Ok(*field)
}

/// Verifies both digest layers and cross-checks every frame against the TOC.
pub fn verify_memory_snapshot(
    path: impl AsRef<Path>,
) -> Result<(SnapshotManifest, Vec<MemoryEntry>), MemoryError> {
    let bytes = fs::read(path).map_err(io_error)?;
    if bytes.len() < HEADER_LEN + FOOTER_LEN {
        return Err(corrupt("snapshot too short"));
    }
    let mut header = &bytes[..HEADER_LEN];
    if &take(&mut header)? != SNAPSHOT_MAGIC
        || u16::from_be_bytes(take(&mut header)?) != SNAPSHOT_VERSION
        || u16::from_be_bytes(take(&mut header)?) != 0
    {
        return Err(corrupt("invalid magic, version or flags"));
    }
    let created_at_ms = u64::from_be_bytes(take(&mut header)?);
    let frame_count = u32::from_be_bytes(take(&mut header)?);
    let toc_end = bytes.len() - FOOTER_LEN;
    let mut footer = &bytes[toc_end..];
    let toc_offset = usize::try_from(u64::from_be_bytes(take(&mut footer)?)).map_err(corrupt)?;
    let toc_len = u32::from_be_bytes(take(&mut footer)?) as usize;
    let stored_digest = take::<32>(&mut footer)?;
    if footer != SNAPSHOT_FOOTER_MAGIC
        || toc_offset < HEADER_LEN
        || toc_offset.checked_add(toc_len) != Some(toc_end)
    {
        return Err(corrupt("invalid footer magic or TOC bounds"));
    }
    let digest = footer_digest(&bytes[..toc_end + 12]);
    if digest[..] != stored_digest {
        return Err(corrupt("footer digest mismatch"));
    }
    let toc: SnapshotToc = serde_json::from_slice(&bytes[toc_offset..toc_end]).map_err(corrupt)?;
    if toc.format_version != SNAPSHOT_VERSION
        || toc.created_at_ms != created_at_ms
        || toc.entry_count != frame_count
        || toc.entries.len() != frame_count as usize
    {
        return Err(corrupt("TOC does not match header"));
    }

    let mut frames = &bytes[HEADER_LEN..toc_offset];
    let mut entries = Vec::with_capacity(toc.entries.len());
    let mut ids = HashSet::new();
    for (index, item) in (0..frame_count).zip(&toc.entries) {
        let start = toc_offset - frames.len();
        if item.frame_index != index
            || item.byte_offset != start as u64
            || take::<1>(&mut frames)? != [FRAME_KIND_ENTRY]
        {
            return Err(corrupt("invalid frame index, offset or kind"));
        }
        let len = u32::from_be_bytes(take(&mut frames)?);
        if len != item.payload_len || len as usize > frames.len() {
            return Err(corrupt("invalid payload length"));
        }
        let payload;
        (payload, frames) = frames.split_at(len as usize);
        let actual = frame_digest(index, &bytes[start..toc_offset - frames.len()]);
        if take::<32>(&mut frames)? != actual[..] || item.frame_sha256 != format!("{actual:x}") {
            return Err(corrupt("frame digest mismatch"));
        }
        let entry: MemoryEntry = serde_json::from_slice(payload).map_err(corrupt)?;
        entry.verify_integrity().map_err(corrupt)?;
        if item.entry_id != entry.entry_id || item.topic != entry.topic || item.scope != entry.scope
        {
            return Err(corrupt("entry does not match TOC"));
        }
        if !ids.insert(&item.entry_id) {
            return Err(corrupt("duplicate entry ID"));
        }
        entries.push(entry);
    }
    if !frames.is_empty() {
        return Err(corrupt("unexpected bytes before TOC"));
    }
    Ok((manifest(toc, bytes.len(), format!("{digest:x}")), entries))
}

/// Validates the entire snapshot before appending any missing entries.
pub fn import_memory_snapshot(
    path: impl AsRef<Path>,
    store: &mut JsonlMemoryStore,
    timestamp_ms: u64,
) -> Result<SnapshotImportReport, MemoryError> {
    let (manifest, entries) = verify_memory_snapshot(path)?;
    let mut report = SnapshotImportReport {
        manifest,
        imported_count: 0,
        skipped_duplicate_count: 0,
    };
    for entry in entries {
        if store.get_entry(&entry.entry_id).is_some() {
            report.skipped_duplicate_count += 1;
        } else {
            store.write_entry(entry, timestamp_ms)?;
            report.imported_count += 1;
        }
    }
    Ok(report)
}
