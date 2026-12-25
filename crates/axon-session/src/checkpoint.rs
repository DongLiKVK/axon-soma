//! Workspace file checkpointing backed by SHA-256 content-addressed blob storage.
//!
//! Layout under `<data_dir>/checkpoints/<session_id>/`:
//! - `blobs/<sha256_hex>` — immutable file contents
//! - `manifests/<checkpoint_id>.json` — one manifest per captured checkpoint

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axon_protocol::sha256_hex;
use serde::{Deserialize, Serialize};

use crate::SessionError;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Snapshot of a single workspace file captured before a mutating turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshotEntry {
    pub rel_path: String,
    pub existed_before: bool,
    pub blob_sha256: Option<String>,
    pub bytes_len: u64,
}

/// Manifest describing the workspace state captured for a session turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCheckpoint {
    pub checkpoint_id: String,
    pub session_id: String,
    pub turn_index: u64,
    pub label: String,
    pub created_at_ms: u64,
    pub files: Vec<FileSnapshotEntry>,
}

/// Read-only preview of what restoring a checkpoint would do to one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreFilePreview {
    pub rel_path: String,
    /// One of `"restore"`, `"delete"`, or `"unchanged"`.
    pub action: String,
    pub diff_summary: String,
}

/// Read-only preview of a whole checkpoint restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePreview {
    pub checkpoint_id: String,
    pub files: Vec<RestoreFilePreview>,
}

/// Outcome of an applied checkpoint restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub checkpoint_id: String,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub unchanged_files: Vec<String>,
}

/// Content-addressed store of workspace checkpoints for a single session.
#[derive(Debug, Clone)]
pub struct WorkspaceCheckpointStore {
    session_id: String,
    session_dir: PathBuf,
    blobs_dir: PathBuf,
    manifests_dir: PathBuf,
}

impl WorkspaceCheckpointStore {
    /// Creates (or opens) the checkpoint store for `session_id` under
    /// `<data_dir>/checkpoints/<session_id>/`.
    pub fn new(
        data_dir: impl AsRef<Path>,
        session_id: impl Into<String>,
    ) -> Result<Self, SessionError> {
        let session_id = session_id.into();
        validate_safe_component("session_id", &session_id)?;

        let session_dir = data_dir
            .as_ref()
            .join("checkpoints")
            .join(session_id.as_str());
        let blobs_dir = session_dir.join("blobs");
        let manifests_dir = session_dir.join("manifests");
        fs::create_dir_all(&blobs_dir).map_err(io_err)?;
        fs::create_dir_all(&manifests_dir).map_err(io_err)?;

        Ok(Self {
            session_id,
            session_dir,
            blobs_dir,
            manifests_dir,
        })
    }

    /// Returns the session-scoped checkpoint directory.
    #[must_use]
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// Returns the content-addressed blob directory.
    #[must_use]
    pub fn blobs_dir(&self) -> &Path {
        &self.blobs_dir
    }

    /// Returns the manifest directory.
    #[must_use]
    pub fn manifests_dir(&self) -> &Path {
        &self.manifests_dir
    }

    /// Captures the pre-write state of `rel_paths` inside `workspace_root`.
    ///
    /// Existing files are hashed and stored as content-addressed blobs; missing files are
    /// recorded as absent so a later restore deletes them.
    pub fn capture_before_write(
        &self,
        workspace_root: &Path,
        turn_index: u64,
        label: &str,
        rel_paths: &[String],
        timestamp_ms: u64,
    ) -> Result<WorkspaceCheckpoint, SessionError> {
        let root = fs::canonicalize(workspace_root).map_err(io_err)?;
        if !root.is_dir() {
            return Err(SessionError::Io(format!(
                "workspace root is not a directory: {}",
                workspace_root.display()
            )));
        }

        let mut seen = BTreeSet::new();
        let mut files = Vec::with_capacity(rel_paths.len());
        for raw in rel_paths {
            let rel_path = normalize_rel_path(raw)?;
            if !seen.insert(rel_path.clone()) {
                continue;
            }
            let target = resolve_within_root(&root, &rel_path)?;
            match read_optional(&target)? {
                Some(bytes) => {
                    let digest = sha256_hex(&bytes);
                    self.store_blob(&digest, &bytes)?;
                    files.push(FileSnapshotEntry {
                        rel_path,
                        existed_before: true,
                        blob_sha256: Some(digest),
                        bytes_len: bytes.len() as u64,
                    });
                }
                None => files.push(FileSnapshotEntry {
                    rel_path,
                    existed_before: false,
                    blob_sha256: None,
                    bytes_len: 0,
                }),
            }
        }

        let checkpoint_id = self.allocate_checkpoint_id(turn_index, label, timestamp_ms, &files)?;
        let checkpoint = WorkspaceCheckpoint {
            checkpoint_id,
            session_id: self.session_id.clone(),
            turn_index,
            label: label.to_string(),
            created_at_ms: timestamp_ms,
            files,
        };

        let manifest_path = self
            .manifests_dir
            .join(format!("{}.json", checkpoint.checkpoint_id));
        let manifest_bytes = serde_json::to_vec_pretty(&checkpoint)
            .map_err(|err| SessionError::Serialization(err.to_string()))?;
        write_atomic(&manifest_path, &manifest_bytes)?;

        Ok(checkpoint)
    }

    /// Lists every checkpoint for this session, sorted by `created_at_ms` then `checkpoint_id`.
    pub fn list_checkpoints(&self) -> Result<Vec<WorkspaceCheckpoint>, SessionError> {
        let mut checkpoints = Vec::new();
        for entry in fs::read_dir(&self.manifests_dir).map_err(io_err)? {
            let entry = entry.map_err(io_err)?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let bytes = fs::read(&path).map_err(io_err)?;
            let checkpoint: WorkspaceCheckpoint = serde_json::from_slice(&bytes)
                .map_err(|err| SessionError::Serialization(err.to_string()))?;
            checkpoints.push(checkpoint);
        }
        checkpoints.sort_by(|left, right| {
            left.created_at_ms
                .cmp(&right.created_at_ms)
                .then_with(|| left.checkpoint_id.cmp(&right.checkpoint_id))
        });
        Ok(checkpoints)
    }

    /// Loads a single checkpoint manifest by identifier.
    pub fn get_checkpoint(&self, checkpoint_id: &str) -> Result<WorkspaceCheckpoint, SessionError> {
        validate_safe_component("checkpoint_id", checkpoint_id)?;
        let path = self.manifests_dir.join(format!("{checkpoint_id}.json"));
        let bytes = fs::read(&path).map_err(|err| {
            SessionError::Io(format!("checkpoint {checkpoint_id} is unavailable: {err}"))
        })?;
        serde_json::from_slice(&bytes).map_err(|err| SessionError::Serialization(err.to_string()))
    }

    /// Computes what [`Self::restore_checkpoint`] would do without touching the filesystem.
    pub fn preview_restore(
        &self,
        workspace_root: &Path,
        checkpoint_id: &str,
    ) -> Result<RestorePreview, SessionError> {
        let root = fs::canonicalize(workspace_root).map_err(io_err)?;
        let checkpoint = self.get_checkpoint(checkpoint_id)?;

        let mut files = Vec::with_capacity(checkpoint.files.len());
        for entry in &checkpoint.files {
            let rel_path = normalize_rel_path(&entry.rel_path)?;
            let target = resolve_within_root(&root, &rel_path)?;
            let current = read_optional(&target)?;

            let (action, summary) = match (&current, entry.existed_before) {
                (Some(current_bytes), true) => {
                    let blob = self.read_blob_entry(entry)?;
                    if current_bytes.as_slice() == blob.as_slice() {
                        ("unchanged", "no changes".to_string())
                    } else {
                        ("restore", summarize_diff(current_bytes, &blob))
                    }
                }
                (None, true) => {
                    let blob = self.read_blob_entry(entry)?;
                    (
                        "restore",
                        format!("create file ({} lines)", line_count(&blob)),
                    )
                }
                (Some(current_bytes), false) => (
                    "delete",
                    format!(
                        "delete file created after checkpoint ({} lines)",
                        line_count(current_bytes)
                    ),
                ),
                (None, false) => ("unchanged", "file absent before and after".to_string()),
            };

            files.push(RestoreFilePreview {
                rel_path,
                action: action.to_string(),
                diff_summary: summary,
            });
        }

        Ok(RestorePreview {
            checkpoint_id: checkpoint.checkpoint_id,
            files,
        })
    }

    /// Restores the workspace to the captured state.
    ///
    /// Every `rel_path` is re-validated against `workspace_root` before any mutation; blobs are
    /// written atomically through a temp file plus rename, and files that did not exist at capture
    /// time are deleted if present.
    pub fn restore_checkpoint(
        &self,
        workspace_root: &Path,
        checkpoint_id: &str,
    ) -> Result<RestoreReport, SessionError> {
        let root = fs::canonicalize(workspace_root).map_err(io_err)?;
        let checkpoint = self.get_checkpoint(checkpoint_id)?;

        let mut report = RestoreReport {
            checkpoint_id: checkpoint.checkpoint_id.clone(),
            restored_files: Vec::new(),
            deleted_files: Vec::new(),
            unchanged_files: Vec::new(),
        };

        for entry in &checkpoint.files {
            let rel_path = normalize_rel_path(&entry.rel_path)?;
            let target = resolve_within_root(&root, &rel_path)?;
            let current = read_optional(&target)?;

            if entry.existed_before {
                let blob = self.read_blob_entry(entry)?;
                if current.as_deref() == Some(blob.as_slice()) {
                    report.unchanged_files.push(rel_path);
                    continue;
                }
                // Re-check containment immediately before creating parents and writing.
                resolve_within_root(&root, &rel_path)?;
                write_atomic(&target, &blob)?;
                report.restored_files.push(rel_path);
            } else if current.is_some() {
                fs::remove_file(&target).map_err(io_err)?;
                report.deleted_files.push(rel_path);
            } else {
                report.unchanged_files.push(rel_path);
            }
        }

        Ok(report)
    }

    fn allocate_checkpoint_id(
        &self,
        turn_index: u64,
        label: &str,
        timestamp_ms: u64,
        files: &[FileSnapshotEntry],
    ) -> Result<String, SessionError> {
        let mut seed = String::new();
        seed.push_str("axon-session/checkpoint/v1\n");
        seed.push_str(&self.session_id);
        seed.push('\n');
        seed.push_str(&turn_index.to_string());
        seed.push('\n');
        seed.push_str(&timestamp_ms.to_string());
        seed.push('\n');
        seed.push_str(label);
        seed.push('\n');
        for entry in files {
            seed.push_str(&entry.rel_path);
            seed.push('|');
            seed.push_str(&entry.bytes_len.to_string());
            seed.push('|');
            seed.push_str(entry.blob_sha256.as_deref().unwrap_or("-"));
            seed.push('\n');
        }
        let digest = sha256_hex(seed.as_bytes());
        let base = format!("ckpt-{turn_index:04}-{}", &digest[..12]);

        let mut candidate = base.clone();
        let mut suffix = 1u32;
        while self
            .manifests_dir
            .join(format!("{candidate}.json"))
            .exists()
        {
            suffix += 1;
            candidate = format!("{base}-{suffix}");
        }
        Ok(candidate)
    }

    fn store_blob(&self, digest: &str, bytes: &[u8]) -> Result<(), SessionError> {
        if !crate::is_valid_sha256_hex(digest) {
            return Err(SessionError::InvalidIdentifier(format!(
                "invalid blob digest: {digest}"
            )));
        }
        let blob_path = self.blobs_dir.join(digest);
        if blob_path.exists() {
            return Ok(());
        }
        write_atomic(&blob_path, bytes)
    }

    fn read_blob_entry(&self, entry: &FileSnapshotEntry) -> Result<Vec<u8>, SessionError> {
        let Some(digest) = entry.blob_sha256.as_deref() else {
            return Err(SessionError::CorruptedRecord {
                line_number: 0,
                reason: format!(
                    "checkpoint entry {} is marked existed_before without a blob digest",
                    entry.rel_path
                ),
            });
        };
        self.read_blob(digest)
    }

    fn read_blob(&self, digest: &str) -> Result<Vec<u8>, SessionError> {
        if !crate::is_valid_sha256_hex(digest) {
            return Err(SessionError::InvalidIdentifier(format!(
                "invalid blob digest: {digest}"
            )));
        }
        let blob_path = self.blobs_dir.join(digest);
        let bytes = fs::read(&blob_path).map_err(|err| {
            SessionError::Io(format!("checkpoint blob {digest} is unavailable: {err}"))
        })?;
        let actual = sha256_hex(&bytes);
        if actual != digest {
            return Err(SessionError::CorruptedRecord {
                line_number: 0,
                reason: format!("checkpoint blob digest mismatch: expected {digest}, got {actual}"),
            });
        }
        Ok(bytes)
    }
}

fn io_err(err: std::io::Error) -> SessionError {
    SessionError::Io(err.to_string())
}

fn validate_safe_component(label: &str, value: &str) -> Result<(), SessionError> {
    if value.trim().is_empty() {
        return Err(SessionError::InvalidIdentifier(format!(
            "{label} must not be empty or whitespace"
        )));
    }
    if value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains("..")
        || value.contains('\0')
    {
        return Err(SessionError::InvalidIdentifier(format!(
            "{label} must be a single safe path component: {value}"
        )));
    }
    Ok(())
}

/// Normalizes a workspace-relative path, rejecting absolute paths and any traversal component.
fn normalize_rel_path(rel_path: &str) -> Result<String, SessionError> {
    if rel_path.trim().is_empty() {
        return Err(SessionError::InvalidIdentifier(
            "rel_path must not be empty or whitespace".to_string(),
        ));
    }
    if rel_path.contains('\0') {
        return Err(SessionError::InvalidIdentifier(format!(
            "rel_path contains a NUL byte: {rel_path:?}"
        )));
    }
    if rel_path.contains('\\') {
        return Err(SessionError::InvalidIdentifier(format!(
            "rel_path must use forward slashes: {rel_path}"
        )));
    }

    let path = Path::new(rel_path);
    if path.is_absolute() {
        return Err(SessionError::InvalidIdentifier(format!(
            "absolute paths are not allowed: {rel_path}"
        )));
    }

    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let Some(part) = part.to_str() else {
                    return Err(SessionError::InvalidIdentifier(format!(
                        "rel_path is not valid UTF-8: {rel_path}"
                    )));
                };
                parts.push(part.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SessionError::InvalidIdentifier(format!(
                    "path traversal is not allowed: {rel_path}"
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(SessionError::InvalidIdentifier(format!(
                    "absolute paths are not allowed: {rel_path}"
                )));
            }
        }
    }

    if parts.is_empty() {
        return Err(SessionError::InvalidIdentifier(format!(
            "rel_path does not reference a file: {rel_path}"
        )));
    }

    Ok(parts.join("/"))
}

/// Joins `rel` onto a canonical `root` and verifies that the resolved target stays inside it,
/// following symlinks through the nearest existing ancestor.
fn resolve_within_root(root: &Path, rel: &str) -> Result<PathBuf, SessionError> {
    let candidate = root.join(rel);
    let mut probe = candidate.clone();
    loop {
        match probe.symlink_metadata() {
            Ok(_) => {
                let canonical = fs::canonicalize(&probe).map_err(|err| {
                    SessionError::InvalidIdentifier(format!(
                        "unable to resolve {}: {err}",
                        probe.display()
                    ))
                })?;
                if !canonical.starts_with(root) {
                    return Err(SessionError::InvalidIdentifier(format!(
                        "resolved path escapes the workspace root: {rel}"
                    )));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !probe.pop() {
                    return Err(SessionError::InvalidIdentifier(format!(
                        "resolved path escapes the workspace root: {rel}"
                    )));
                }
            }
            Err(err) => return Err(io_err(err)),
        }
    }
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, SessionError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err(err)),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SessionError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(io_err)?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| SessionError::Io(format!("invalid file name: {}", path.display())))?;
    let nonce = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".{file_name}.axon-tmp-{}-{nonce}",
        std::process::id()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_data()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(io_err(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(io_err(err));
    }
    Ok(())
}

fn line_count(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let text = String::from_utf8_lossy(bytes);
    text.lines().count().max(1)
}

fn summarize_diff(current: &[u8], target: &[u8]) -> String {
    let current_text = String::from_utf8_lossy(current);
    let target_text = String::from_utf8_lossy(target);

    let mut deltas: HashMap<&str, i64> = HashMap::new();
    for line in current_text.lines() {
        *deltas.entry(line).or_insert(0) -= 1;
    }
    for line in target_text.lines() {
        *deltas.entry(line).or_insert(0) += 1;
    }

    let mut added = 0usize;
    let mut removed = 0usize;
    for delta in deltas.values() {
        if *delta > 0 {
            added += *delta as usize;
        } else {
            removed += delta.unsigned_abs() as usize;
        }
    }

    format!(
        "+{added} -{removed} lines ({} -> {} lines)",
        line_count(current),
        line_count(target)
    )
}
