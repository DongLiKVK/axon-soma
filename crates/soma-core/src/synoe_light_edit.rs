//! Synoe V1.1.2 S03 (Phase 0C) — Controlled file/Git operation intents and L03 verification.
//!
//! # Module Contract (V1.1.2 §20.3)
//! - **Single writer**: This module does NOT create a second task database. Callers supply an
//!   [`OperationIntentSink`] backed by the authoritative control store (`axon-store` in production,
//!   [`InMemoryIntentSink`] or test fixtures in unit/integration tests).
//! - **Allowed callers**: Soma controlled tool runtime and interactive light-edit handler.
//! - **Failure types**: [`LightEditError`] covers path escape, `.git/` direct-write prohibition,
//!   authorization gaps, fail-closed intent submission failure, atomic replacement failure, Git
//!   command failure, fault injection, and blind-replay refusal.
//! - **Recovery**: After interruption or restart, call [`verify_unclosed_operations`] to classify
//!   each unclosed intent into [`VerificationClass`] (`Executed`, `NotExecuted`, `Conflict`, or
//!   `Unknown`), and gate retries through [`guard_replay`] / [`can_safely_retry`].
//! - **Verification tests**: `crates/soma-core/tests/synoe_light_edit_l03.rs`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use axon_protocol::sha256_hex;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Errors produced by controlled file/Git edits, intent logging, and crash verification.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LightEditError {
    #[error("invalid workspace path `{path}`: {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("workspace path `{path}` escapes workspace root: {reason}")]
    PathEscapesWorkspace { path: String, reason: String },

    #[error("direct write into `.git/` metadata path is forbidden: `{path}`")]
    GitMetadataPathForbidden { path: String },

    #[error("direct edit authorization required for `{action}`")]
    AuthorizationRequired { action: String },

    #[error("failed to submit operation intent `{op_id}` (fail-closed): {reason}")]
    IntentSubmitFailed { op_id: String, reason: String },

    #[error("failed to query operation intents: {reason}")]
    IntentQueryFailed { reason: String },

    #[error("failed to record observed result for `{op_id}`: {reason}")]
    ObservedRecordFailed { op_id: String, reason: String },

    #[error("failed to write temporary file for `{path}`: {reason}")]
    TempWriteFailed { path: String, reason: String },

    #[error("failed to atomically replace `{path}`: {reason}")]
    AtomicReplaceFailed { path: String, reason: String },

    #[error("I/O error at `{path}`: {reason}")]
    Io { path: String, reason: String },

    #[error("invalid input: {reason}")]
    InvalidInput { reason: String },

    #[error("git command `{command}` failed (exit={exit_code:?}): {stderr}")]
    GitCommandFailed {
        command: String,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error(
        "blind replay forbidden for op `{op_id}` (classification={classification:?}): {reason}"
    )]
    BlindReplayForbidden {
        op_id: String,
        classification: VerificationClass,
        reason: String,
    },

    #[error("fault injected at {point:?} for op `{op_id}`: {detail}")]
    FaultInjected {
        point: FaultPoint,
        op_id: String,
        detail: String,
    },
}

/// Fault injection stage reported by [`FaultHook`] errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultPoint {
    BeforeWrite,
    AfterTempWrite,
    AfterWriteBeforeReceipt,
}

/// Identity context binding every operation intent to a specific Task/Attempt/epoch (§8.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationContext {
    pub project_id: String,
    pub worktree_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub epoch: u64,
    pub auth_version: u64,
}

/// Kind of observable side effect recorded as an operation intent (§11.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    FileWrite,
    FileDelete,
    FileUndo,
    GitRefUpdate,
    GitCommit,
    ExternalWrite,
}

/// Target descriptor for an [`OperationIntent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OperationTarget {
    File {
        workspace_root: String,
        rel_path: String,
    },
    Git {
        repo_root: String,
        worktree_id: String,
        target_ref: String,
    },
    External {
        provider: String,
        request_id: String,
        idempotency_key: String,
    },
}

/// Observed or expected state of a workspace file (§11.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub existed: bool,
    pub sha256: Option<String>,
    pub len: Option<u64>,
    pub readonly: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_bytes: Option<Vec<u8>>,
}

impl FileState {
    /// Returns a state descriptor representing a file that does not exist.
    pub fn absent() -> Self {
        Self {
            existed: false,
            sha256: None,
            len: None,
            readonly: None,
            snapshot_bytes: None,
        }
    }

    /// Returns true if `actual` matches this state's existence, digest, and length (when known).
    pub fn matches_state(&self, actual: &Self) -> bool {
        if self.existed != actual.existed {
            return false;
        }
        if !self.existed {
            return true;
        }
        match (&self.sha256, &actual.sha256) {
            (Some(exp), Some(act)) if exp == act => {}
            _ => return false,
        }
        if let (Some(exp_len), Some(act_len)) = (self.len, actual.len)
            && exp_len != act_len
        {
            return false;
        }
        true
    }
}

/// Concrete Git state snapshot for a repository ref, tree, index, and dirty list (§11.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStateSnapshot {
    pub repo_root: String,
    pub worktree_id: String,
    pub target_ref: String,
    pub ref_oid: String,
    pub tree_oid: String,
    pub dirty_files: Vec<String>,
    pub index_digest: String,
}

impl GitStateSnapshot {
    /// Compares ref OID, tree OID, dirty file list, and index digest (never commit messages).
    pub fn matches_strictly(&self, other: &Self) -> bool {
        self.target_ref == other.target_ref
            && self.ref_oid == other.ref_oid
            && self.tree_oid == other.tree_oid
            && self.dirty_files == other.dirty_files
            && self.index_digest == other.index_digest
    }
}

/// Expected post-operation Git state when `ref_oid` may not be known prior to commit creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitExpectedPostState {
    pub repo_root: String,
    pub worktree_id: String,
    pub target_ref: String,
    pub expected_ref_oid: Option<String>,
    pub parent_ref_oid: Option<String>,
    pub expected_tree_oid: String,
    pub expected_dirty_files: Vec<String>,
    pub expected_index_digest: Option<String>,
}

/// External side-effect state tracked for reconciliation (§11.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalWriteStatus {
    Pending,
    ConfirmedApplied,
    ConfirmedNotApplied,
    Unknown,
}

/// Metadata captured for an external write intent (§11.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalState {
    pub provider: String,
    pub request_id: String,
    pub idempotency_key: String,
    pub queryable: bool,
    pub status: ExternalWriteStatus,
    pub receipt_digest: Option<String>,
}

/// Polymorphic pre/expected/actual state stored on intents and observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OperationState {
    File(FileState),
    Git(GitStateSnapshot),
    GitExpectation(GitExpectedPostState),
    External(ExternalState),
}

/// Write-ahead intent persisted before any side effect is performed (§11.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationIntent {
    pub op_id: String,
    pub context: OperationContext,
    pub seq: u64,
    pub batch_id: Option<String>,
    pub batch_index: usize,
    pub batch_total: usize,
    pub kind: OperationKind,
    pub target: OperationTarget,
    pub pre_state: OperationState,
    pub expected_post_state: OperationState,
    pub created_at_ms: u64,
}

/// Terminal or reconciled status recorded in [`OperationObserved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedStatus {
    Completed,
    BackfilledCompleted,
    AbortedBeforeWrite,
    Conflict,
    Unknown,
}

/// Observed outcome appended after an intent executes, aborts, conflicts, or is backfilled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationObserved {
    pub op_id: String,
    pub status: ObservedStatus,
    pub actual_post_state: Option<OperationState>,
    pub detail: String,
    pub observed_at_ms: u64,
}

/// Combined intent and optional observation stored by an [`OperationIntentSink`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub intent: OperationIntent,
    pub observed: Option<OperationObserved>,
}

/// Filter selecting unclosed intents for crash verification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationScope {
    pub project_id: Option<String>,
    pub worktree_id: Option<String>,
    pub task_id: Option<String>,
    pub attempt_id: Option<String>,
}

impl VerificationScope {
    /// Returns true if `ctx` matches every populated field of this scope.
    pub fn matches(&self, ctx: &OperationContext) -> bool {
        if let Some(ref v) = self.project_id
            && &ctx.project_id != v
        {
            return false;
        }
        if let Some(ref v) = self.worktree_id
            && &ctx.worktree_id != v
        {
            return false;
        }
        if let Some(ref v) = self.task_id
            && &ctx.task_id != v
        {
            return false;
        }
        if let Some(ref v) = self.attempt_id
            && &ctx.attempt_id != v
        {
            return false;
        }
        true
    }
}

/// Control-store adapter trait. Failing `submit_intent` MUST block the side effect (fail-closed).
pub trait OperationIntentSink: Send + Sync {
    /// Persists an operation intent before execution. Returning `Err` aborts the write.
    fn submit_intent(&self, intent: &OperationIntent) -> Result<(), String>;

    /// Persists the observed outcome for a previously submitted `op_id`.
    fn record_observed(&self, observed: &OperationObserved) -> Result<(), String>;

    /// Returns all intents matching `scope` that do not yet have an observation.
    fn list_unclosed_intents(
        &self,
        scope: &VerificationScope,
    ) -> Result<Vec<OperationIntent>, String>;

    /// Returns the stored record for `op_id`, if present.
    fn get_record(&self, op_id: &str) -> Result<Option<OperationRecord>, String>;
}

/// In-memory [`OperationIntentSink`] adapter for lightweight wiring and local tests.
#[derive(Debug, Default)]
pub struct InMemoryIntentSink {
    records: RwLock<BTreeMap<String, OperationRecord>>,
}

impl InMemoryIntentSink {
    /// Creates an empty in-memory intent sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of all recorded intents and observations.
    pub fn all_records(&self) -> Vec<OperationRecord> {
        self.records.read().values().cloned().collect()
    }
}

impl OperationIntentSink for InMemoryIntentSink {
    fn submit_intent(&self, intent: &OperationIntent) -> Result<(), String> {
        let mut records = self.records.write();
        if records.contains_key(&intent.op_id) {
            return Err(format!("duplicate op_id `{}`", intent.op_id));
        }
        records.insert(
            intent.op_id.clone(),
            OperationRecord {
                intent: intent.clone(),
                observed: None,
            },
        );
        Ok(())
    }

    fn record_observed(&self, observed: &OperationObserved) -> Result<(), String> {
        let mut records = self.records.write();
        let Some(entry) = records.get_mut(&observed.op_id) else {
            return Err(format!(
                "cannot record observation for unknown op_id `{}`",
                observed.op_id
            ));
        };
        entry.observed = Some(observed.clone());
        Ok(())
    }

    fn list_unclosed_intents(
        &self,
        scope: &VerificationScope,
    ) -> Result<Vec<OperationIntent>, String> {
        let records = self.records.read();
        let mut out: Vec<OperationIntent> = records
            .values()
            .filter(|r| r.observed.is_none() && scope.matches(&r.intent.context))
            .map(|r| r.intent.clone())
            .collect();
        out.sort_by(|a, b| {
            a.seq
                .cmp(&b.seq)
                .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
                .then_with(|| a.op_id.cmp(&b.op_id))
        });
        Ok(out)
    }

    fn get_record(&self, op_id: &str) -> Result<Option<OperationRecord>, String> {
        Ok(self.records.read().get(op_id).cloned())
    }
}

/// Fault-injection hook invoked around irreversible write boundaries (§11.3 & L03).
pub trait FaultHook: Send + Sync {
    /// Invoked after the intent is committed and before any filesystem/Git mutation starts.
    fn before_write(&self, _intent: &OperationIntent) -> Result<(), String> {
        Ok(())
    }

    /// Invoked after temp file write + `sync_all()`, before atomic `fs::rename`.
    fn after_temp_write(&self, _intent: &OperationIntent, _temp_path: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Invoked after the target mutation succeeded and before `record_observed` is called.
    fn after_write_before_receipt(&self, _intent: &OperationIntent) -> Result<(), String> {
        Ok(())
    }
}

/// Default no-op [`FaultHook`] implementation for normal execution.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopFaultHook;

impl FaultHook for NoopFaultHook {}

/// Canonicalized workspace-relative target path proven to remain inside the workspace root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalWorkspacePath {
    pub workspace_root: PathBuf,
    pub rel_path: String,
    pub abs_path: PathBuf,
}

/// Validates and canonicalizes `rel` inside `root`, rejecting traversal, NUL, Windows ADS,
/// UNC/device prefixes, reserved device names, symlink/junction escapes, and `.git/` writes.
///
/// On success, `rel_path` is always normalized with `/` separators.
pub fn canonicalize_workspace_path(
    root: &Path,
    rel: &str,
) -> Result<CanonicalWorkspacePath, LightEditError> {
    let root_str = root.to_string_lossy();
    if root_str.is_empty() || root_str.contains('\0') {
        return Err(LightEditError::InvalidPath {
            path: root_str.into_owned(),
            reason: "workspace root must be non-empty and contain no NUL bytes".to_string(),
        });
    }
    if rel.is_empty() {
        return Err(LightEditError::InvalidPath {
            path: rel.to_string(),
            reason: "relative path must not be empty".to_string(),
        });
    }
    if rel.contains('\0') {
        return Err(LightEditError::InvalidPath {
            path: rel.to_string(),
            reason: "path must not contain NUL bytes".to_string(),
        });
    }
    if rel.starts_with(r"\\") || rel.starts_with("//") || rel.starts_with(r"\??\") {
        return Err(LightEditError::PathEscapesWorkspace {
            path: rel.to_string(),
            reason: "UNC or device path prefix is forbidden".to_string(),
        });
    }
    if rel.contains(':') {
        return Err(LightEditError::InvalidPath {
            path: rel.to_string(),
            reason: "colon (drive prefix or Windows ADS) is forbidden in relative path".to_string(),
        });
    }
    if rel.starts_with('/') || rel.starts_with('\\') || Path::new(rel).is_absolute() {
        return Err(LightEditError::PathEscapesWorkspace {
            path: rel.to_string(),
            reason: "absolute path is forbidden".to_string(),
        });
    }

    let canonical_root = fs::canonicalize(root).map_err(|e| LightEditError::InvalidPath {
        path: root.display().to_string(),
        reason: format!("failed to canonicalize workspace root: {e}"),
    })?;
    if !canonical_root.is_dir() {
        return Err(LightEditError::InvalidPath {
            path: root.display().to_string(),
            reason: "workspace root is not a directory".to_string(),
        });
    }

    let mut segments: Vec<&str> = Vec::new();
    for raw in rel.split(['/', '\\']) {
        if raw.is_empty() || raw == "." {
            continue;
        }
        if raw == ".." {
            return Err(LightEditError::PathEscapesWorkspace {
                path: rel.to_string(),
                reason: "parent traversal (`..`) is forbidden".to_string(),
            });
        }
        if raw.ends_with('.') || raw.ends_with(' ') {
            return Err(LightEditError::InvalidPath {
                path: rel.to_string(),
                reason: format!("path segment `{raw}` ends with forbidden dot or space"),
            });
        }
        if is_windows_reserved_name(raw) {
            return Err(LightEditError::InvalidPath {
                path: rel.to_string(),
                reason: format!("path segment `{raw}` is a reserved Windows device name"),
            });
        }
        segments.push(raw);
    }

    if segments.is_empty() {
        return Err(LightEditError::InvalidPath {
            path: rel.to_string(),
            reason: "relative path must resolve to a file inside workspace".to_string(),
        });
    }
    if segments.iter().any(|s| is_git_metadata_segment(s)) {
        return Err(LightEditError::GitMetadataPathForbidden {
            path: segments.join("/"),
        });
    }

    // Walk every existing component to catch symlinks and Windows directory junctions.
    let mut current = canonical_root.clone();
    let mut resolved_segments: Vec<String> = Vec::with_capacity(segments.len());
    let mut hit_missing = false;

    for seg in &segments {
        let candidate = current.join(seg);
        if hit_missing {
            current = candidate;
            resolved_segments.push((*seg).to_string());
            continue;
        }

        match fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    let resolved = fs::canonicalize(&candidate).map_err(|e| {
                        LightEditError::PathEscapesWorkspace {
                            path: rel.to_string(),
                            reason: format!(
                                "failed to resolve symlink/junction `{}`: {e}",
                                candidate.display()
                            ),
                        }
                    })?;
                    let sub_rel =
                        strip_workspace_root(&canonical_root, &resolved).ok_or_else(|| {
                            LightEditError::PathEscapesWorkspace {
                                path: rel.to_string(),
                                reason: format!(
                                    "symlink/junction target `{}` escapes workspace root",
                                    resolved.display()
                                ),
                            }
                        })?;
                    if sub_rel.is_empty() {
                        return Err(LightEditError::InvalidPath {
                            path: rel.to_string(),
                            reason: "symlink/junction resolves to workspace root directory"
                                .to_string(),
                        });
                    }
                    if sub_rel.iter().any(|s| is_git_metadata_segment(s)) {
                        return Err(LightEditError::GitMetadataPathForbidden {
                            path: sub_rel.join("/"),
                        });
                    }
                    current = resolved;
                    resolved_segments = sub_rel;
                } else {
                    current = candidate;
                    resolved_segments.push((*seg).to_string());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                hit_missing = true;
                current = candidate;
                resolved_segments.push((*seg).to_string());
            }
            Err(e) => {
                return Err(LightEditError::Io {
                    path: candidate.display().to_string(),
                    reason: format!("failed to inspect path metadata: {e}"),
                });
            }
        }
    }

    if resolved_segments.is_empty() {
        return Err(LightEditError::InvalidPath {
            path: rel.to_string(),
            reason: "resolved relative path is empty".to_string(),
        });
    }
    if resolved_segments.iter().any(|s| is_git_metadata_segment(s)) {
        return Err(LightEditError::GitMetadataPathForbidden {
            path: resolved_segments.join("/"),
        });
    }

    // Final prefix guard on the absolute target.
    if strip_workspace_root(&canonical_root, &current).is_none() {
        return Err(LightEditError::PathEscapesWorkspace {
            path: rel.to_string(),
            reason: "resolved path escapes canonical workspace root".to_string(),
        });
    }

    Ok(CanonicalWorkspacePath {
        workspace_root: canonical_root,
        rel_path: resolved_segments.join("/"),
        abs_path: current,
    })
}

fn is_git_metadata_segment(seg: &str) -> bool {
    seg.eq_ignore_ascii_case(".git")
}

fn is_windows_reserved_name(seg: &str) -> bool {
    let stem = seg.split('.').next().unwrap_or(seg).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn normalize_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn components_equal(a: &Component<'_>, b: &Component<'_>) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

fn strip_workspace_root(root: &Path, candidate: &Path) -> Option<Vec<String>> {
    let norm_root = normalize_verbatim_prefix(root);
    let norm_cand = normalize_verbatim_prefix(candidate);
    let root_comps: Vec<Component<'_>> = norm_root.components().collect();
    let cand_comps: Vec<Component<'_>> = norm_cand.components().collect();
    if cand_comps.len() < root_comps.len() {
        return None;
    }
    for (rc, cc) in root_comps.iter().zip(cand_comps.iter()) {
        if !components_equal(rc, cc) {
            return None;
        }
    }
    let mut rel = Vec::with_capacity(cand_comps.len() - root_comps.len());
    for comp in &cand_comps[root_comps.len()..] {
        match comp {
            Component::Normal(s) => rel.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(rel)
}

/// Authorization gate controlling whether a light edit may write to disk (§10.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EditAuthorization {
    /// Preview diff only: never submits a write intent and never touches disk.
    PreviewOnly,
    /// Direct workspace edit authorized at `auth_version`.
    DirectEdit { auth_version: u64 },
}

/// Request to apply (or preview) a single controlled workspace file edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEditRequest {
    pub context: OperationContext,
    pub workspace_root: PathBuf,
    pub rel_path: String,
    pub new_bytes: Vec<u8>,
    /// Expected SHA-256 hex digest of the existing file, or `None` if expecting creation.
    pub expected_pre_sha256: Option<String>,
    pub authorization: EditAuthorization,
    pub op_id: Option<String>,
    pub seq: u64,
    pub batch_id: Option<String>,
    pub batch_index: usize,
    pub batch_total: usize,
}

/// Product outcome of a controlled single-file edit (§12.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LightEditOutcome {
    PatchPresented {
        rel_path: String,
        pre_sha256: Option<String>,
        expected_post_sha256: String,
        unified_diff: String,
        written: bool,
    },
    EditApplied {
        op_id: String,
        auth_version: u64,
        rel_path: String,
        pre_sha256: Option<String>,
        post_sha256: String,
        unified_diff: String,
    },
    EditConflict {
        op_id: Option<String>,
        rel_path: String,
        expected_pre_sha256: Option<String>,
        actual_pre_sha256: Option<String>,
        stopped_stage: String,
        external_preserved: bool,
    },
}

/// Applies or previews a single controlled file edit with intent-before-write and atomic replace.
pub fn apply_file_edit(
    sink: &dyn OperationIntentSink,
    req: &FileEditRequest,
    hook: &dyn FaultHook,
) -> Result<LightEditOutcome, LightEditError> {
    let canonical = canonicalize_workspace_path(&req.workspace_root, &req.rel_path)?;
    let pre_state = read_file_state(&canonical.abs_path)?;
    let expected_post_sha256 = sha256_hex(&req.new_bytes);
    let expected_post_len = req.new_bytes.len() as u64;
    let pre_bytes = pre_state.snapshot_bytes.as_deref().unwrap_or(&[]);
    let unified_diff = build_unified_diff(&canonical.rel_path, pre_bytes, &req.new_bytes);

    let auth_version = match req.authorization {
        EditAuthorization::PreviewOnly => {
            return Ok(LightEditOutcome::PatchPresented {
                rel_path: canonical.rel_path,
                pre_sha256: pre_state.sha256,
                expected_post_sha256,
                unified_diff,
                written: false,
            });
        }
        EditAuthorization::DirectEdit { auth_version } => {
            if auth_version != req.context.auth_version {
                return Err(LightEditError::AuthorizationRequired {
                    action: format!(
                        "edit `{}` (auth_version {auth_version} != context {})",
                        canonical.rel_path, req.context.auth_version
                    ),
                });
            }
            auth_version
        }
    };

    // Pre-intent optimistic concurrency check.
    if pre_state.sha256 != req.expected_pre_sha256 {
        return Ok(LightEditOutcome::EditConflict {
            op_id: None,
            rel_path: canonical.rel_path,
            expected_pre_sha256: req.expected_pre_sha256.clone(),
            actual_pre_sha256: pre_state.sha256,
            stopped_stage: "pre_intent_check".to_string(),
            external_preserved: true,
        });
    }

    let op_id = req
        .op_id
        .clone()
        .unwrap_or_else(|| format!("op-{}", Uuid::new_v4()));
    let expected_post_state = FileState {
        existed: true,
        sha256: Some(expected_post_sha256.clone()),
        len: Some(expected_post_len),
        readonly: pre_state.readonly,
        snapshot_bytes: None,
    };
    let intent = OperationIntent {
        op_id: op_id.clone(),
        context: req.context.clone(),
        seq: req.seq,
        batch_id: req.batch_id.clone(),
        batch_index: req.batch_index,
        batch_total: req.batch_total,
        kind: OperationKind::FileWrite,
        target: OperationTarget::File {
            workspace_root: canonical.workspace_root.display().to_string(),
            rel_path: canonical.rel_path.clone(),
        },
        pre_state: OperationState::File(pre_state.clone()),
        expected_post_state: OperationState::File(expected_post_state.clone()),
        created_at_ms: now_epoch_ms(),
    };

    // Fail-closed: if the intent cannot be persisted, do NOT touch disk.
    sink.submit_intent(&intent)
        .map_err(|reason| LightEditError::IntentSubmitFailed {
            op_id: op_id.clone(),
            reason,
        })?;

    hook.before_write(&intent)
        .map_err(|detail| LightEditError::FaultInjected {
            point: FaultPoint::BeforeWrite,
            op_id: op_id.clone(),
            detail,
        })?;

    // Secondary pre-write conflict & path-escape/symlink recheck after intent persistence.
    let rechecked_path = recheck_unchanged_file_path(&req.workspace_root, &canonical.rel_path)
        .map_err(|err| {
            let _ = sink.record_observed(&OperationObserved {
                op_id: op_id.clone(),
                status: ObservedStatus::Conflict,
                actual_post_state: None,
                detail: format!("target path drifted or became unsafe after intent commit: {err}"),
                observed_at_ms: now_epoch_ms(),
            });
            err
        })?;
    let rechecked_state = read_file_state(&rechecked_path.abs_path)?;
    if rechecked_state.existed != pre_state.existed || rechecked_state.sha256 != pre_state.sha256 {
        let mut actual_no_bytes = rechecked_state.clone();
        actual_no_bytes.snapshot_bytes = None;
        record_observed_checked(
            sink,
            OperationObserved {
                op_id: op_id.clone(),
                status: ObservedStatus::Conflict,
                actual_post_state: Some(OperationState::File(actual_no_bytes)),
                detail: "concurrent modification detected after intent commit; write aborted"
                    .to_string(),
                observed_at_ms: now_epoch_ms(),
            },
        )?;
        return Ok(LightEditOutcome::EditConflict {
            op_id: Some(op_id),
            rel_path: canonical.rel_path,
            expected_pre_sha256: req.expected_pre_sha256.clone(),
            actual_pre_sha256: rechecked_state.sha256,
            stopped_stage: "pre_write_recheck".to_string(),
            external_preserved: true,
        });
    }

    match atomic_write_and_replace(
        sink,
        &intent,
        &rechecked_path.abs_path,
        &pre_state,
        &req.new_bytes,
        hook,
    )? {
        ReplaceStatus::Replaced => {}
        ReplaceStatus::Conflict(conflict) => {
            return Ok(LightEditOutcome::EditConflict {
                op_id: Some(op_id),
                rel_path: canonical.rel_path,
                expected_pre_sha256: req.expected_pre_sha256.clone(),
                actual_pre_sha256: conflict.sha256,
                stopped_stage: "pre_rename_recheck".to_string(),
                external_preserved: true,
            });
        }
    }

    hook.after_write_before_receipt(&intent)
        .map_err(|detail| LightEditError::FaultInjected {
            point: FaultPoint::AfterWriteBeforeReceipt,
            op_id: op_id.clone(),
            detail,
        })?;

    record_observed_checked(
        sink,
        OperationObserved {
            op_id: op_id.clone(),
            status: ObservedStatus::Completed,
            actual_post_state: Some(OperationState::File(expected_post_state)),
            detail: "file edit written atomically".to_string(),
            observed_at_ms: now_epoch_ms(),
        },
    )?;

    Ok(LightEditOutcome::EditApplied {
        op_id,
        auth_version,
        rel_path: canonical.rel_path,
        pre_sha256: pre_state.sha256,
        post_sha256: expected_post_sha256,
        unified_diff,
    })
}

/// Applies a controlled file deletion with intent logging and conflict protection.
pub fn apply_file_delete(
    sink: &dyn OperationIntentSink,
    context: &OperationContext,
    workspace_root: &Path,
    rel_path: &str,
    expected_pre_sha256: &str,
    authorization: EditAuthorization,
    seq: u64,
    hook: &dyn FaultHook,
) -> Result<LightEditOutcome, LightEditError> {
    let canonical = canonicalize_workspace_path(workspace_root, rel_path)?;
    let pre_state = read_file_state(&canonical.abs_path)?;
    let pre_bytes = pre_state.snapshot_bytes.as_deref().unwrap_or(&[]);
    let unified_diff = build_unified_diff(&canonical.rel_path, pre_bytes, &[]);

    let auth_version = match authorization {
        EditAuthorization::PreviewOnly => {
            return Ok(LightEditOutcome::PatchPresented {
                rel_path: canonical.rel_path,
                pre_sha256: pre_state.sha256,
                expected_post_sha256: sha256_hex(&[]),
                unified_diff,
                written: false,
            });
        }
        EditAuthorization::DirectEdit { auth_version } => {
            if auth_version != context.auth_version {
                return Err(LightEditError::AuthorizationRequired {
                    action: format!("delete `{}`", canonical.rel_path),
                });
            }
            auth_version
        }
    };

    if !pre_state.existed || pre_state.sha256.as_deref() != Some(expected_pre_sha256) {
        return Ok(LightEditOutcome::EditConflict {
            op_id: None,
            rel_path: canonical.rel_path,
            expected_pre_sha256: Some(expected_pre_sha256.to_string()),
            actual_pre_sha256: pre_state.sha256,
            stopped_stage: "pre_intent_check".to_string(),
            external_preserved: true,
        });
    }

    let op_id = format!("op-{}", Uuid::new_v4());
    let expected_post_state = FileState::absent();
    let intent = OperationIntent {
        op_id: op_id.clone(),
        context: context.clone(),
        seq,
        batch_id: None,
        batch_index: 0,
        batch_total: 1,
        kind: OperationKind::FileDelete,
        target: OperationTarget::File {
            workspace_root: canonical.workspace_root.display().to_string(),
            rel_path: canonical.rel_path.clone(),
        },
        pre_state: OperationState::File(pre_state.clone()),
        expected_post_state: OperationState::File(expected_post_state.clone()),
        created_at_ms: now_epoch_ms(),
    };

    sink.submit_intent(&intent)
        .map_err(|reason| LightEditError::IntentSubmitFailed {
            op_id: op_id.clone(),
            reason,
        })?;
    hook.before_write(&intent)
        .map_err(|detail| LightEditError::FaultInjected {
            point: FaultPoint::BeforeWrite,
            op_id: op_id.clone(),
            detail,
        })?;

    let rechecked_path =
        recheck_unchanged_file_path(workspace_root, &canonical.rel_path).map_err(|err| {
            let _ = sink.record_observed(&OperationObserved {
                op_id: op_id.clone(),
                status: ObservedStatus::Conflict,
                actual_post_state: None,
                detail: format!("target path drifted or became unsafe before delete: {err}"),
                observed_at_ms: now_epoch_ms(),
            });
            err
        })?;
    let rechecked_state = read_file_state(&rechecked_path.abs_path)?;
    if rechecked_state.sha256 != pre_state.sha256 || rechecked_state.existed != pre_state.existed {
        record_observed_checked(
            sink,
            OperationObserved {
                op_id: op_id.clone(),
                status: ObservedStatus::Conflict,
                actual_post_state: Some(OperationState::File(FileState {
                    snapshot_bytes: None,
                    ..rechecked_state.clone()
                })),
                detail: "concurrent modification before delete".to_string(),
                observed_at_ms: now_epoch_ms(),
            },
        )?;
        return Ok(LightEditOutcome::EditConflict {
            op_id: Some(op_id),
            rel_path: canonical.rel_path,
            expected_pre_sha256: Some(expected_pre_sha256.to_string()),
            actual_pre_sha256: rechecked_state.sha256,
            stopped_stage: "pre_delete_recheck".to_string(),
            external_preserved: true,
        });
    }

    fs::remove_file(&rechecked_path.abs_path).map_err(|e| LightEditError::Io {
        path: rechecked_path.abs_path.display().to_string(),
        reason: format!("failed to delete file: {e}"),
    })?;

    hook.after_write_before_receipt(&intent)
        .map_err(|detail| LightEditError::FaultInjected {
            point: FaultPoint::AfterWriteBeforeReceipt,
            op_id: op_id.clone(),
            detail,
        })?;

    record_observed_checked(
        sink,
        OperationObserved {
            op_id: op_id.clone(),
            status: ObservedStatus::Completed,
            actual_post_state: Some(OperationState::File(expected_post_state)),
            detail: "file deleted".to_string(),
            observed_at_ms: now_epoch_ms(),
        },
    )?;

    Ok(LightEditOutcome::EditApplied {
        op_id,
        auth_version,
        rel_path: canonical.rel_path,
        pre_sha256: pre_state.sha256,
        post_sha256: sha256_hex(&[]),
        unified_diff,
    })
}

/// Progress status of an individual item inside [`apply_file_batch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchItemStatus {
    NotStarted,
    Applied,
    PatchPresented,
    Conflict,
    Failed,
}

/// Per-file progress record emitted by [`apply_file_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchItemProgress {
    pub batch_index: usize,
    pub batch_total: usize,
    pub op_id: Option<String>,
    pub seq: u64,
    pub rel_path: String,
    pub status: BatchItemStatus,
    pub detail: String,
}

/// Result of executing a multi-file batch. Stops on first conflict or error without rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchEditOutcome {
    pub batch_id: String,
    pub items: Vec<BatchItemProgress>,
    pub stopped_at_index: Option<usize>,
    pub halted_error: Option<String>,
}

/// Applies multiple file edits sequentially with distinct `op_id`s and monotonic `seq`.
///
/// On conflict or error, already applied files and their intent logs remain intact, execution
/// stops immediately, and subsequent items are marked [`BatchItemStatus::NotStarted`].
pub fn apply_file_batch(
    sink: &dyn OperationIntentSink,
    batch_id: &str,
    base_seq: u64,
    requests: &[FileEditRequest],
    hook: &dyn FaultHook,
) -> BatchEditOutcome {
    let total = requests.len();
    let mut items = Vec::with_capacity(total);
    let mut stopped_at_index = None;
    let mut halted_error = None;

    for (idx, raw) in requests.iter().enumerate() {
        let seq = base_seq + idx as u64;
        if stopped_at_index.is_some() {
            items.push(BatchItemProgress {
                batch_index: idx,
                batch_total: total,
                op_id: None,
                seq,
                rel_path: raw.rel_path.clone(),
                status: BatchItemStatus::NotStarted,
                detail: "skipped because an earlier batch item halted".to_string(),
            });
            continue;
        }

        let op_id = raw
            .op_id
            .clone()
            .unwrap_or_else(|| format!("op-{}", Uuid::new_v4()));
        let mut req = raw.clone();
        req.op_id = Some(op_id.clone());
        req.seq = seq;
        req.batch_id = Some(batch_id.to_string());
        req.batch_index = idx;
        req.batch_total = total;

        match apply_file_edit(sink, &req, hook) {
            Ok(LightEditOutcome::EditApplied {
                op_id: applied_op,
                rel_path,
                ..
            }) => {
                items.push(BatchItemProgress {
                    batch_index: idx,
                    batch_total: total,
                    op_id: Some(applied_op),
                    seq,
                    rel_path,
                    status: BatchItemStatus::Applied,
                    detail: "applied".to_string(),
                });
            }
            Ok(LightEditOutcome::PatchPresented { rel_path, .. }) => {
                items.push(BatchItemProgress {
                    batch_index: idx,
                    batch_total: total,
                    op_id: None,
                    seq,
                    rel_path,
                    status: BatchItemStatus::PatchPresented,
                    detail: "preview only; not written".to_string(),
                });
            }
            Ok(LightEditOutcome::EditConflict {
                op_id: conflict_op,
                rel_path,
                stopped_stage,
                ..
            }) => {
                stopped_at_index = Some(idx);
                items.push(BatchItemProgress {
                    batch_index: idx,
                    batch_total: total,
                    op_id: conflict_op,
                    seq,
                    rel_path,
                    status: BatchItemStatus::Conflict,
                    detail: format!("conflict at {stopped_stage}; batch halted"),
                });
            }
            Err(err) => {
                let err_str = err.to_string();
                stopped_at_index = Some(idx);
                halted_error = Some(err_str.clone());
                items.push(BatchItemProgress {
                    batch_index: idx,
                    batch_total: total,
                    op_id: Some(op_id),
                    seq,
                    rel_path: raw.rel_path.clone(),
                    status: BatchItemStatus::Failed,
                    detail: err_str,
                });
            }
        }
    }

    BatchEditOutcome {
        batch_id: batch_id.to_string(),
        items,
        stopped_at_index,
        halted_error,
    }
}

/// Outcome of attempting to undo a previous controlled file edit (L03).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum UndoOutcome {
    Undone {
        undo_op_id: String,
        original_op_id: String,
        rel_path: String,
        restored_existed: bool,
        restored_sha256: Option<String>,
    },
    Conflict {
        original_op_id: String,
        rel_path: String,
        expected_post_sha256: Option<String>,
        actual_sha256: Option<String>,
        reverse_unified_diff: String,
        external_preserved: bool,
    },
    PreviewOnly {
        original_op_id: String,
        rel_path: String,
        reverse_unified_diff: String,
    },
}

/// Undoes a previous file operation only if the current disk digest matches that operation's
/// expected post-write state. If modified externally, preserves external edits and returns a
/// reverse unified diff.
#[allow(clippy::too_many_arguments)]
pub fn undo_file_edit(
    sink: &dyn OperationIntentSink,
    context: &OperationContext,
    workspace_root: &Path,
    original_op_id: &str,
    authorization: EditAuthorization,
    seq: u64,
    hook: &dyn FaultHook,
) -> Result<UndoOutcome, LightEditError> {
    let record = sink
        .get_record(original_op_id)
        .map_err(|reason| LightEditError::IntentQueryFailed { reason })?
        .ok_or_else(|| LightEditError::InvalidInput {
            reason: format!("original op_id `{original_op_id}` not found"),
        })?;

    if !matches!(
        record.intent.kind,
        OperationKind::FileWrite | OperationKind::FileDelete | OperationKind::FileUndo
    ) {
        return Err(LightEditError::InvalidInput {
            reason: format!(
                "op_id `{original_op_id}` kind {:?} is not undoable as a file edit",
                record.intent.kind
            ),
        });
    }

    if !matches!(
        record.observed.as_ref().map(|o| o.status),
        Some(ObservedStatus::Completed | ObservedStatus::BackfilledCompleted)
    ) {
        return Err(LightEditError::InvalidInput {
            reason: format!(
                "op_id `{original_op_id}` has observed status {:?}; only Completed/BackfilledCompleted edits can be undone",
                record.observed.as_ref().map(|o| o.status)
            ),
        });
    }

    let rel_path = match &record.intent.target {
        OperationTarget::File { rel_path, .. } => rel_path.clone(),
        other => {
            return Err(LightEditError::InvalidInput {
                reason: format!("expected file target for undo, got {other:?}"),
            });
        }
    };

    let (orig_pre, orig_expected_post) =
        match (&record.intent.pre_state, &record.intent.expected_post_state) {
            (OperationState::File(pre), OperationState::File(post)) => (pre.clone(), post.clone()),
            _ => {
                return Err(LightEditError::InvalidInput {
                    reason: format!("op_id `{original_op_id}` lacks file pre/post state"),
                });
            }
        };

    if orig_pre.existed && orig_pre.snapshot_bytes.is_none() {
        return Err(LightEditError::InvalidInput {
            reason: format!("op_id `{original_op_id}` is missing pre-write snapshot bytes"),
        });
    }

    let canonical = canonicalize_workspace_path(workspace_root, &rel_path)?;
    let current = read_file_state(&canonical.abs_path)?;
    let current_bytes = current.snapshot_bytes.as_deref().unwrap_or(&[]);
    let restore_bytes = orig_pre.snapshot_bytes.as_deref().unwrap_or(&[]);
    let reverse_unified_diff =
        build_unified_diff(&canonical.rel_path, current_bytes, restore_bytes);

    match authorization {
        EditAuthorization::PreviewOnly => {
            return Ok(UndoOutcome::PreviewOnly {
                original_op_id: original_op_id.to_string(),
                rel_path: canonical.rel_path,
                reverse_unified_diff,
            });
        }
        EditAuthorization::DirectEdit { auth_version } => {
            if auth_version != context.auth_version {
                return Err(LightEditError::AuthorizationRequired {
                    action: format!("undo `{}` (op `{original_op_id}`)", canonical.rel_path),
                });
            }
        }
    }

    if !orig_expected_post.matches_state(&current) {
        return Ok(UndoOutcome::Conflict {
            original_op_id: original_op_id.to_string(),
            rel_path: canonical.rel_path,
            expected_post_sha256: orig_expected_post.sha256,
            actual_sha256: current.sha256,
            reverse_unified_diff,
            external_preserved: true,
        });
    }

    let undo_op_id = format!("op-{}", Uuid::new_v4());
    let expected_restored = FileState {
        existed: orig_pre.existed,
        sha256: orig_pre.sha256.clone(),
        len: orig_pre.len,
        readonly: orig_pre.readonly,
        snapshot_bytes: None,
    };
    let intent = OperationIntent {
        op_id: undo_op_id.clone(),
        context: context.clone(),
        seq,
        batch_id: None,
        batch_index: 0,
        batch_total: 1,
        kind: OperationKind::FileUndo,
        target: OperationTarget::File {
            workspace_root: canonical.workspace_root.display().to_string(),
            rel_path: canonical.rel_path.clone(),
        },
        pre_state: OperationState::File(current.clone()),
        expected_post_state: OperationState::File(expected_restored.clone()),
        created_at_ms: now_epoch_ms(),
    };

    sink.submit_intent(&intent)
        .map_err(|reason| LightEditError::IntentSubmitFailed {
            op_id: undo_op_id.clone(),
            reason,
        })?;
    hook.before_write(&intent)
        .map_err(|detail| LightEditError::FaultInjected {
            point: FaultPoint::BeforeWrite,
            op_id: undo_op_id.clone(),
            detail,
        })?;

    let rechecked_path =
        recheck_unchanged_file_path(workspace_root, &canonical.rel_path).map_err(|err| {
            let _ = sink.record_observed(&OperationObserved {
                op_id: undo_op_id.clone(),
                status: ObservedStatus::Conflict,
                actual_post_state: None,
                detail: format!("target path drifted or became unsafe before undo restore: {err}"),
                observed_at_ms: now_epoch_ms(),
            });
            err
        })?;
    let rechecked = read_file_state(&rechecked_path.abs_path)?;
    if !orig_expected_post.matches_state(&rechecked) {
        record_observed_checked(
            sink,
            OperationObserved {
                op_id: undo_op_id,
                status: ObservedStatus::Conflict,
                actual_post_state: Some(OperationState::File(FileState {
                    snapshot_bytes: None,
                    ..rechecked.clone()
                })),
                detail: "concurrent modification detected before undo restore".to_string(),
                observed_at_ms: now_epoch_ms(),
            },
        )?;
        let rechecked_bytes = rechecked.snapshot_bytes.as_deref().unwrap_or(&[]);
        let reverse_diff = build_unified_diff(&canonical.rel_path, rechecked_bytes, restore_bytes);
        return Ok(UndoOutcome::Conflict {
            original_op_id: original_op_id.to_string(),
            rel_path: canonical.rel_path,
            expected_post_sha256: orig_expected_post.sha256,
            actual_sha256: rechecked.sha256,
            reverse_unified_diff: reverse_diff,
            external_preserved: true,
        });
    }

    if orig_pre.existed {
        if let ReplaceStatus::Conflict(conflict) = atomic_write_and_replace(
            sink,
            &intent,
            &rechecked_path.abs_path,
            &current,
            restore_bytes,
            hook,
        )? {
            let conflict_bytes = conflict.snapshot_bytes.as_deref().unwrap_or(&[]);
            let reverse_diff =
                build_unified_diff(&canonical.rel_path, conflict_bytes, restore_bytes);
            return Ok(UndoOutcome::Conflict {
                original_op_id: original_op_id.to_string(),
                rel_path: canonical.rel_path,
                expected_post_sha256: orig_expected_post.sha256,
                actual_sha256: conflict.sha256,
                reverse_unified_diff: reverse_diff,
                external_preserved: true,
            });
        }
    } else if rechecked_path.abs_path.exists() {
        fs::remove_file(&rechecked_path.abs_path).map_err(|e| LightEditError::Io {
            path: rechecked_path.abs_path.display().to_string(),
            reason: format!("failed to remove file during undo: {e}"),
        })?;
    }

    hook.after_write_before_receipt(&intent)
        .map_err(|detail| LightEditError::FaultInjected {
            point: FaultPoint::AfterWriteBeforeReceipt,
            op_id: undo_op_id.clone(),
            detail,
        })?;

    record_observed_checked(
        sink,
        OperationObserved {
            op_id: undo_op_id.clone(),
            status: ObservedStatus::Completed,
            actual_post_state: Some(OperationState::File(expected_restored.clone())),
            detail: format!("undid op `{original_op_id}`"),
            observed_at_ms: now_epoch_ms(),
        },
    )?;

    Ok(UndoOutcome::Undone {
        undo_op_id,
        original_op_id: original_op_id.to_string(),
        rel_path: canonical.rel_path,
        restored_existed: expected_restored.existed,
        restored_sha256: expected_restored.sha256,
    })
}

/// Outcome of a checked Git operation (`update-ref` CAS or staged commit).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum GitOpOutcome {
    Applied {
        op_id: String,
        before: GitStateSnapshot,
        after: GitStateSnapshot,
    },
    Conflict {
        op_id: Option<String>,
        reason: String,
        actual: GitStateSnapshot,
    },
}

/// Controlled Git operations adapter enforcing strict ref/tree/dirty checks (§11.3).
#[derive(Debug, Default, Clone, Copy)]
pub struct GitOpsAdapter;

impl GitOpsAdapter {
    /// Creates a new [`GitOpsAdapter`].
    pub fn new() -> Self {
        Self
    }

    /// Captures the current ref OID, tree OID, dirty file list, and index digest.
    pub fn capture_state(
        &self,
        repo_root: &Path,
        worktree_id: &str,
        target_ref: &str,
    ) -> Result<GitStateSnapshot, LightEditError> {
        validate_git_ref(target_ref)?;
        let canonical_root = fs::canonicalize(repo_root).map_err(|e| LightEditError::Io {
            path: repo_root.display().to_string(),
            reason: format!("failed to canonicalize git repo root: {e}"),
        })?;
        let ref_oid = run_git(&canonical_root, &["rev-parse", "--verify", target_ref])?
            .trim()
            .to_string();
        let tree_expr = format!("{ref_oid}^{{tree}}");
        let tree_oid = run_git(&canonical_root, &["rev-parse", "--verify", &tree_expr])?
            .trim()
            .to_string();
        let status_raw = run_git_bytes(
            &canonical_root,
            &["status", "--porcelain=v1", "-z", "-uall"],
        )?;
        let dirty_files = parse_porcelain_dirty_paths(&status_raw);
        let stage_raw = run_git_bytes(&canonical_root, &["ls-files", "--stage", "-z"])?;
        let index_digest = sha256_hex(&stage_raw);

        Ok(GitStateSnapshot {
            repo_root: canonical_root.display().to_string(),
            worktree_id: worktree_id.to_string(),
            target_ref: target_ref.to_string(),
            ref_oid,
            tree_oid,
            dirty_files,
            index_digest,
        })
    }

    /// Returns the SHA-1/256 tree OID for the current Git index (`git write-tree`).
    pub fn write_tree(&self, repo_root: &Path) -> Result<String, LightEditError> {
        let canonical_root = fs::canonicalize(repo_root).map_err(|e| LightEditError::Io {
            path: repo_root.display().to_string(),
            reason: format!("failed to canonicalize git repo root: {e}"),
        })?;
        Ok(run_git(&canonical_root, &["write-tree"])?
            .trim()
            .to_string())
    }

    /// Updates `target_ref` using `git update-ref <ref> <new_oid> <old_oid>` CAS with intent logging.
    #[allow(clippy::too_many_arguments)]
    pub fn update_ref_checked(
        &self,
        sink: &dyn OperationIntentSink,
        context: &OperationContext,
        repo_root: &Path,
        target_ref: &str,
        old_oid: &str,
        new_oid: &str,
        seq: u64,
        hook: &dyn FaultHook,
    ) -> Result<GitOpOutcome, LightEditError> {
        validate_git_ref(target_ref)?;
        validate_git_oid(old_oid, "old_oid")?;
        validate_git_oid(new_oid, "new_oid")?;

        let pre = self.capture_state(repo_root, &context.worktree_id, target_ref)?;
        if pre.ref_oid != old_oid {
            return Ok(GitOpOutcome::Conflict {
                op_id: None,
                reason: format!(
                    "ref `{target_ref}` drifted before update: expected `{old_oid}`, actual `{}`",
                    pre.ref_oid
                ),
                actual: pre,
            });
        }

        let canonical_root = PathBuf::from(&pre.repo_root);
        let new_tree_expr = format!("{new_oid}^{{tree}}");
        let expected_tree_oid =
            run_git(&canonical_root, &["rev-parse", "--verify", &new_tree_expr])?
                .trim()
                .to_string();

        let expected_post = GitStateSnapshot {
            repo_root: pre.repo_root.clone(),
            worktree_id: pre.worktree_id.clone(),
            target_ref: target_ref.to_string(),
            ref_oid: new_oid.to_string(),
            tree_oid: expected_tree_oid,
            dirty_files: pre.dirty_files.clone(),
            index_digest: pre.index_digest.clone(),
        };

        let op_id = format!("op-{}", Uuid::new_v4());
        let intent = OperationIntent {
            op_id: op_id.clone(),
            context: context.clone(),
            seq,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
            kind: OperationKind::GitRefUpdate,
            target: OperationTarget::Git {
                repo_root: pre.repo_root.clone(),
                worktree_id: context.worktree_id.clone(),
                target_ref: target_ref.to_string(),
            },
            pre_state: OperationState::Git(pre.clone()),
            expected_post_state: OperationState::Git(expected_post),
            created_at_ms: now_epoch_ms(),
        };

        sink.submit_intent(&intent)
            .map_err(|reason| LightEditError::IntentSubmitFailed {
                op_id: op_id.clone(),
                reason,
            })?;
        hook.before_write(&intent)
            .map_err(|detail| LightEditError::FaultInjected {
                point: FaultPoint::BeforeWrite,
                op_id: op_id.clone(),
                detail,
            })?;

        match run_git(
            &canonical_root,
            &["update-ref", target_ref, new_oid, old_oid],
        ) {
            Ok(_) => {}
            Err(err) => {
                let actual =
                    self.capture_state(&canonical_root, &context.worktree_id, target_ref)?;
                let status = if actual.matches_strictly(&pre) {
                    ObservedStatus::AbortedBeforeWrite
                } else {
                    ObservedStatus::Conflict
                };
                record_observed_checked(
                    sink,
                    OperationObserved {
                        op_id: op_id.clone(),
                        status,
                        actual_post_state: Some(OperationState::Git(actual.clone())),
                        detail: format!("git update-ref failed: {err}"),
                        observed_at_ms: now_epoch_ms(),
                    },
                )?;
                return Ok(GitOpOutcome::Conflict {
                    op_id: Some(op_id),
                    reason: err.to_string(),
                    actual,
                });
            }
        }

        hook.after_write_before_receipt(&intent).map_err(|detail| {
            LightEditError::FaultInjected {
                point: FaultPoint::AfterWriteBeforeReceipt,
                op_id: op_id.clone(),
                detail,
            }
        })?;

        let after = self.capture_state(&canonical_root, &context.worktree_id, target_ref)?;
        record_observed_checked(
            sink,
            OperationObserved {
                op_id: op_id.clone(),
                status: ObservedStatus::Completed,
                actual_post_state: Some(OperationState::Git(after.clone())),
                detail: format!("updated ref `{target_ref}` from `{old_oid}` to `{new_oid}`"),
                observed_at_ms: now_epoch_ms(),
            },
        )?;

        Ok(GitOpOutcome::Applied {
            op_id,
            before: pre,
            after,
        })
    }

    /// Commits already-staged changes after verifying `ref_oid`, `tree_oid`, and `expected_dirty`.
    /// Persists the intent before invoking `git commit` and records the observed state afterwards.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_staged_checked(
        &self,
        sink: &dyn OperationIntentSink,
        context: &OperationContext,
        repo_root: &Path,
        target_ref: &str,
        expected_ref_oid: &str,
        expected_tree_oid: &str,
        expected_dirty: &[String],
        message: &str,
        seq: u64,
        hook: &dyn FaultHook,
    ) -> Result<GitOpOutcome, LightEditError> {
        validate_git_ref(target_ref)?;
        validate_git_oid(expected_ref_oid, "expected_ref_oid")?;
        validate_git_oid(expected_tree_oid, "expected_tree_oid")?;
        if message.trim().is_empty() {
            return Err(LightEditError::InvalidInput {
                reason: "commit message must not be empty".to_string(),
            });
        }

        let pre = self.capture_state(repo_root, &context.worktree_id, target_ref)?;
        let canonical_root = PathBuf::from(&pre.repo_root);
        let head_ref = git_head_symbolic_ref(&canonical_root)?;
        if !head_matches_target_ref(head_ref.as_deref(), target_ref) {
            return Ok(GitOpOutcome::Conflict {
                op_id: None,
                reason: format!(
                    "HEAD ({:?}) does not point to target_ref `{target_ref}`; refusing to commit to wrong ref",
                    head_ref
                ),
                actual: pre,
            });
        }
        let staged_tree_oid = self.write_tree(&canonical_root)?;
        let normalized_expected_dirty = normalize_sorted_paths(expected_dirty);

        if pre.ref_oid != expected_ref_oid
            || staged_tree_oid != expected_tree_oid
            || pre.dirty_files != normalized_expected_dirty
        {
            return Ok(GitOpOutcome::Conflict {
                op_id: None,
                reason: format!(
                    "pre-commit state mismatch: ref expected `{expected_ref_oid}` got `{}`, tree expected `{expected_tree_oid}` got `{staged_tree_oid}`, dirty expected {:?} got {:?}",
                    pre.ref_oid, normalized_expected_dirty, pre.dirty_files
                ),
                actual: pre,
            });
        }

        let status_raw = run_git_bytes(
            &canonical_root,
            &["status", "--porcelain=v1", "-z", "-uall"],
        )?;
        let expected_post_dirty = parse_post_commit_dirty_paths(&status_raw);

        let op_id = format!("op-{}", Uuid::new_v4());
        let expected_post = GitExpectedPostState {
            repo_root: pre.repo_root.clone(),
            worktree_id: pre.worktree_id.clone(),
            target_ref: target_ref.to_string(),
            expected_ref_oid: None,
            parent_ref_oid: Some(expected_ref_oid.to_string()),
            expected_tree_oid: expected_tree_oid.to_string(),
            expected_dirty_files: expected_post_dirty,
            expected_index_digest: None,
        };

        let intent = OperationIntent {
            op_id: op_id.clone(),
            context: context.clone(),
            seq,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
            kind: OperationKind::GitCommit,
            target: OperationTarget::Git {
                repo_root: pre.repo_root.clone(),
                worktree_id: context.worktree_id.clone(),
                target_ref: target_ref.to_string(),
            },
            pre_state: OperationState::Git(pre.clone()),
            expected_post_state: OperationState::GitExpectation(expected_post),
            created_at_ms: now_epoch_ms(),
        };

        sink.submit_intent(&intent)
            .map_err(|reason| LightEditError::IntentSubmitFailed {
                op_id: op_id.clone(),
                reason,
            })?;
        hook.before_write(&intent)
            .map_err(|detail| LightEditError::FaultInjected {
                point: FaultPoint::BeforeWrite,
                op_id: op_id.clone(),
                detail,
            })?;

        let recheck_head = git_head_symbolic_ref(&canonical_root)?;
        let recheck_state =
            self.capture_state(&canonical_root, &context.worktree_id, target_ref)?;
        let recheck_tree = self.write_tree(&canonical_root)?;
        if !head_matches_target_ref(recheck_head.as_deref(), target_ref)
            || recheck_state.ref_oid != expected_ref_oid
            || recheck_tree != expected_tree_oid
            || recheck_state.dirty_files != normalized_expected_dirty
            || recheck_state.index_digest != pre.index_digest
        {
            let reason = format!(
                "post-intent pre-commit drift: HEAD={recheck_head:?} target={target_ref}, ref={} (expected {expected_ref_oid}), tree={recheck_tree} (expected {expected_tree_oid}), dirty={:?} (expected {:?})",
                recheck_state.ref_oid, recheck_state.dirty_files, normalized_expected_dirty
            );
            record_observed_checked(
                sink,
                OperationObserved {
                    op_id: op_id.clone(),
                    status: ObservedStatus::Conflict,
                    actual_post_state: Some(OperationState::Git(recheck_state.clone())),
                    detail: reason.clone(),
                    observed_at_ms: now_epoch_ms(),
                },
            )?;
            return Ok(GitOpOutcome::Conflict {
                op_id: Some(op_id),
                reason,
                actual: recheck_state,
            });
        }

        run_git(&canonical_root, &["commit", "-m", message])?;

        hook.after_write_before_receipt(&intent).map_err(|detail| {
            LightEditError::FaultInjected {
                point: FaultPoint::AfterWriteBeforeReceipt,
                op_id: op_id.clone(),
                detail,
            }
        })?;

        let after = self.capture_state(&canonical_root, &context.worktree_id, target_ref)?;
        record_observed_checked(
            sink,
            OperationObserved {
                op_id: op_id.clone(),
                status: ObservedStatus::Completed,
                actual_post_state: Some(OperationState::Git(after.clone())),
                detail: format!(
                    "committed staged tree `{expected_tree_oid}` on `{target_ref}` -> `{}`",
                    after.ref_oid
                ),
                observed_at_ms: now_epoch_ms(),
            },
        )?;

        Ok(GitOpOutcome::Applied {
            op_id,
            before: pre,
            after,
        })
    }
}

/// Inputs required by [`verify_unclosed_operations`] to classify unclosed intents safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationContext {
    /// True only when the previous executor owning the unclosed intent is confirmed dead.
    pub old_executor_dead: bool,
    pub now_ms: u64,
}

/// Four-way classification of an unclosed operation intent (§11.3 & L03).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationClass {
    Executed,
    NotExecuted,
    Conflict,
    Unknown,
}

/// Reconciliation outcome for a single unclosed operation intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationOutcome {
    pub op_id: String,
    pub kind: OperationKind,
    pub classification: VerificationClass,
    pub retry_allowed: bool,
    pub requires_manual_reconciliation: bool,
    pub backfilled_observed: bool,
    pub detail: String,
}

/// Verifies all unclosed intents matching `scope` and backfills `Observed(BackfilledCompleted)`
/// whenever the target strictly matches its expected post-state.
pub fn verify_unclosed_operations(
    sink: &dyn OperationIntentSink,
    scope: &VerificationScope,
    ctx: VerificationContext,
) -> Result<Vec<VerificationOutcome>, LightEditError> {
    let intents = sink
        .list_unclosed_intents(scope)
        .map_err(|reason| LightEditError::IntentQueryFailed { reason })?;
    let mut outcomes = Vec::with_capacity(intents.len());
    for intent in intents {
        outcomes.push(verify_single_intent(sink, &intent, ctx)?);
    }
    Ok(outcomes)
}

/// Returns true only if `outcome` is `NotExecuted` and `old_executor_dead` is confirmed true.
pub fn can_safely_retry(outcome: &VerificationOutcome, old_executor_dead: bool) -> bool {
    old_executor_dead
        && outcome.classification == VerificationClass::NotExecuted
        && outcome.retry_allowed
}

/// Hard-rejects blind replay for `Unknown`, `Conflict`, `Executed`, or live old executors.
pub fn guard_replay(
    outcome: &VerificationOutcome,
    old_executor_dead: bool,
) -> Result<(), LightEditError> {
    if can_safely_retry(outcome, old_executor_dead) {
        return Ok(());
    }
    let reason = if !old_executor_dead {
        "old executor is not confirmed dead".to_string()
    } else {
        match outcome.classification {
            VerificationClass::Executed => {
                "operation already executed and must not be replayed".to_string()
            }
            VerificationClass::Conflict => {
                "target conflicts with both pre-state and expected post-state".to_string()
            }
            VerificationClass::Unknown => {
                "operation state is unknown; manual reconciliation required".to_string()
            }
            VerificationClass::NotExecuted => {
                "retry flag is disabled on verification outcome".to_string()
            }
        }
    };
    Err(LightEditError::BlindReplayForbidden {
        op_id: outcome.op_id.clone(),
        classification: outcome.classification,
        reason,
    })
}

fn verify_single_intent(
    sink: &dyn OperationIntentSink,
    intent: &OperationIntent,
    ctx: VerificationContext,
) -> Result<VerificationOutcome, LightEditError> {
    if !ctx.old_executor_dead {
        return Ok(unknown_outcome(
            intent,
            "old executor is not confirmed dead; cannot prove execution status",
        ));
    }

    match intent.kind {
        OperationKind::ExternalWrite => Ok(unknown_outcome(
            intent,
            "external write cannot be verified locally; freeze quota and reconcile manually",
        )),
        OperationKind::FileWrite | OperationKind::FileDelete | OperationKind::FileUndo => {
            verify_file_intent(sink, intent, ctx.now_ms)
        }
        OperationKind::GitRefUpdate | OperationKind::GitCommit => {
            verify_git_intent(sink, intent, ctx.now_ms)
        }
    }
}

fn verify_file_intent(
    sink: &dyn OperationIntentSink,
    intent: &OperationIntent,
    now_ms: u64,
) -> Result<VerificationOutcome, LightEditError> {
    let (workspace_root, rel_path) = match &intent.target {
        OperationTarget::File {
            workspace_root,
            rel_path,
        } => (workspace_root, rel_path),
        _ => return Ok(unknown_outcome(intent, "file intent missing file target")),
    };

    let (pre, expected) = match (&intent.pre_state, &intent.expected_post_state) {
        (OperationState::File(pre), OperationState::File(exp)) => (pre, exp),
        _ => return Ok(unknown_outcome(intent, "file intent missing file state")),
    };

    if (expected.existed && expected.sha256.is_none()) || (pre.existed && pre.sha256.is_none()) {
        return Ok(unknown_outcome(
            intent,
            "missing pre-state or expected post-state SHA-256 digest",
        ));
    }
    if pre.existed == expected.existed && pre.sha256 == expected.sha256 {
        return Ok(unknown_outcome(
            intent,
            "pre-state and expected post-state are indistinguishable",
        ));
    }

    let canonical = match recheck_unchanged_file_path(Path::new(workspace_root), rel_path) {
        Ok(c) => c,
        Err(err) => {
            return Ok(unknown_outcome(
                intent,
                &format!("target path unreadable, redirected, or unsafe: {err}"),
            ));
        }
    };

    let actual = match read_file_state(&canonical.abs_path) {
        Ok(state) => state,
        Err(err) => {
            return Ok(unknown_outcome(
                intent,
                &format!("failed to read target file for verification: {err}"),
            ));
        }
    };

    if expected.matches_state(&actual) {
        record_observed_checked(
            sink,
            OperationObserved {
                op_id: intent.op_id.clone(),
                status: ObservedStatus::BackfilledCompleted,
                actual_post_state: Some(OperationState::File(FileState {
                    snapshot_bytes: None,
                    ..actual
                })),
                detail: "verified expected post-state on disk; backfilled completion".to_string(),
                observed_at_ms: now_ms,
            },
        )?;
        Ok(VerificationOutcome {
            op_id: intent.op_id.clone(),
            kind: intent.kind,
            classification: VerificationClass::Executed,
            retry_allowed: false,
            requires_manual_reconciliation: false,
            backfilled_observed: true,
            detail: "matches expected post-state; backfilled Completed".to_string(),
        })
    } else if pre.matches_state(&actual) {
        Ok(VerificationOutcome {
            op_id: intent.op_id.clone(),
            kind: intent.kind,
            classification: VerificationClass::NotExecuted,
            retry_allowed: true,
            requires_manual_reconciliation: false,
            backfilled_observed: false,
            detail: "matches pre-state and old executor is confirmed dead".to_string(),
        })
    } else {
        Ok(VerificationOutcome {
            op_id: intent.op_id.clone(),
            kind: intent.kind,
            classification: VerificationClass::Conflict,
            retry_allowed: false,
            requires_manual_reconciliation: true,
            backfilled_observed: false,
            detail: format!(
                "file state matches neither pre ({:?}) nor expected post ({:?}); actual={:?}",
                pre.sha256, expected.sha256, actual.sha256
            ),
        })
    }
}

fn verify_git_intent(
    sink: &dyn OperationIntentSink,
    intent: &OperationIntent,
    now_ms: u64,
) -> Result<VerificationOutcome, LightEditError> {
    let (repo_root, worktree_id, target_ref) = match &intent.target {
        OperationTarget::Git {
            repo_root,
            worktree_id,
            target_ref,
        } => (repo_root, worktree_id, target_ref),
        _ => return Ok(unknown_outcome(intent, "git intent missing git target")),
    };

    let pre = match &intent.pre_state {
        OperationState::Git(snap) => snap,
        _ => {
            return Ok(unknown_outcome(
                intent,
                "git intent missing pre-state snapshot",
            ));
        }
    };

    let actual =
        match GitOpsAdapter::new().capture_state(Path::new(repo_root), worktree_id, target_ref) {
            Ok(snap) => snap,
            Err(err) => {
                return Ok(unknown_outcome(
                    intent,
                    &format!("git repository inaccessible or ref unreadable: {err}"),
                ));
            }
        };

    match &intent.expected_post_state {
        OperationState::Git(expected) => {
            if expected.ref_oid.is_empty() || expected.tree_oid.is_empty() {
                return Ok(unknown_outcome(
                    intent,
                    "expected git snapshot missing ref_oid or tree_oid",
                ));
            }
            if pre.matches_strictly(expected) {
                return Ok(unknown_outcome(
                    intent,
                    "git pre-state and expected post-state are indistinguishable",
                ));
            }
            if actual.matches_strictly(expected) {
                record_observed_checked(
                    sink,
                    OperationObserved {
                        op_id: intent.op_id.clone(),
                        status: ObservedStatus::BackfilledCompleted,
                        actual_post_state: Some(OperationState::Git(actual)),
                        detail: "verified expected git ref/tree/dirty state; backfilled completion"
                            .to_string(),
                        observed_at_ms: now_ms,
                    },
                )?;
                Ok(VerificationOutcome {
                    op_id: intent.op_id.clone(),
                    kind: intent.kind,
                    classification: VerificationClass::Executed,
                    retry_allowed: false,
                    requires_manual_reconciliation: false,
                    backfilled_observed: true,
                    detail: "git ref/tree/dirty/index match expected post-state".to_string(),
                })
            } else if actual.matches_strictly(pre) {
                Ok(VerificationOutcome {
                    op_id: intent.op_id.clone(),
                    kind: intent.kind,
                    classification: VerificationClass::NotExecuted,
                    retry_allowed: true,
                    requires_manual_reconciliation: false,
                    backfilled_observed: false,
                    detail: "git state matches pre-state and old executor is confirmed dead"
                        .to_string(),
                })
            } else {
                Ok(VerificationOutcome {
                    op_id: intent.op_id.clone(),
                    kind: intent.kind,
                    classification: VerificationClass::Conflict,
                    retry_allowed: false,
                    requires_manual_reconciliation: true,
                    backfilled_observed: false,
                    detail: format!(
                        "git drift detected: expected ref={} tree={} dirty={:?}, actual ref={} tree={} dirty={:?}",
                        expected.ref_oid,
                        expected.tree_oid,
                        expected.dirty_files,
                        actual.ref_oid,
                        actual.tree_oid,
                        actual.dirty_files
                    ),
                })
            }
        }
        OperationState::GitExpectation(exp) => {
            if exp.expected_tree_oid.is_empty() || exp.expected_ref_oid.as_deref() == Some("") {
                return Ok(unknown_outcome(
                    intent,
                    "git expectation missing tree_oid or has empty expected_ref_oid",
                ));
            }
            let pre_matches_exp = matches_git_expectation(pre, exp);
            if let Some(ref exp_ref) = exp.expected_ref_oid {
                if pre_matches_exp && pre.ref_oid == *exp_ref {
                    return Ok(unknown_outcome(
                        intent,
                        "git pre-state and expected post-state are indistinguishable",
                    ));
                }
                if actual.ref_oid == *exp_ref && matches_git_expectation(&actual, exp) {
                    record_observed_checked(
                        sink,
                        OperationObserved {
                            op_id: intent.op_id.clone(),
                            status: ObservedStatus::BackfilledCompleted,
                            actual_post_state: Some(OperationState::Git(actual)),
                            detail: "verified git expectation; backfilled completion".to_string(),
                            observed_at_ms: now_ms,
                        },
                    )?;
                    return Ok(VerificationOutcome {
                        op_id: intent.op_id.clone(),
                        kind: intent.kind,
                        classification: VerificationClass::Executed,
                        retry_allowed: false,
                        requires_manual_reconciliation: false,
                        backfilled_observed: true,
                        detail: "git expectation matched strictly".to_string(),
                    });
                }
                if actual.matches_strictly(pre) {
                    return Ok(VerificationOutcome {
                        op_id: intent.op_id.clone(),
                        kind: intent.kind,
                        classification: VerificationClass::NotExecuted,
                        retry_allowed: true,
                        requires_manual_reconciliation: false,
                        backfilled_observed: false,
                        detail: "git state matches pre-state and old executor is confirmed dead"
                            .to_string(),
                    });
                }
                return Ok(conflict_git_outcome(intent, exp, &actual));
            }

            // Expected ref_oid omitted (e.g. GitCommit): verify tree, dirty list, ref advanced,
            // and parent OID match (never commit message).
            if matches_git_expectation(&actual, exp) && actual.ref_oid != pre.ref_oid {
                if let Some(ref expected_parent) = exp.parent_ref_oid {
                    let parent_expr = format!("{}^", actual.ref_oid);
                    let parent_oid = match run_git(
                        Path::new(repo_root),
                        &["rev-parse", "--verify", &parent_expr],
                    ) {
                        Ok(out) => out.trim().to_string(),
                        Err(_) => {
                            return Ok(conflict_git_outcome(intent, exp, &actual));
                        }
                    };
                    if &parent_oid != expected_parent {
                        return Ok(conflict_git_outcome(intent, exp, &actual));
                    }
                }
                record_observed_checked(
                    sink,
                    OperationObserved {
                        op_id: intent.op_id.clone(),
                        status: ObservedStatus::BackfilledCompleted,
                        actual_post_state: Some(OperationState::Git(actual)),
                        detail:
                            "verified committed tree, parent, and dirty list; backfilled completion"
                                .to_string(),
                        observed_at_ms: now_ms,
                    },
                )?;
                Ok(VerificationOutcome {
                    op_id: intent.op_id.clone(),
                    kind: intent.kind,
                    classification: VerificationClass::Executed,
                    retry_allowed: false,
                    requires_manual_reconciliation: false,
                    backfilled_observed: true,
                    detail: "git commit tree/parent/dirty list match expectation".to_string(),
                })
            } else if actual.matches_strictly(pre) {
                if pre_matches_exp {
                    Ok(unknown_outcome(
                        intent,
                        "git pre-state and expected commit post-state are indistinguishable",
                    ))
                } else {
                    Ok(VerificationOutcome {
                        op_id: intent.op_id.clone(),
                        kind: intent.kind,
                        classification: VerificationClass::NotExecuted,
                        retry_allowed: true,
                        requires_manual_reconciliation: false,
                        backfilled_observed: false,
                        detail: "git state matches pre-state and old executor is confirmed dead"
                            .to_string(),
                    })
                }
            } else {
                Ok(conflict_git_outcome(intent, exp, &actual))
            }
        }
        _ => Ok(unknown_outcome(
            intent,
            "git intent missing expected git post-state",
        )),
    }
}

fn matches_git_expectation(snap: &GitStateSnapshot, exp: &GitExpectedPostState) -> bool {
    snap.target_ref == exp.target_ref
        && snap.tree_oid == exp.expected_tree_oid
        && snap.dirty_files == exp.expected_dirty_files
        && exp
            .expected_index_digest
            .as_ref()
            .is_none_or(|d| d == &snap.index_digest)
}

fn conflict_git_outcome(
    intent: &OperationIntent,
    exp: &GitExpectedPostState,
    actual: &GitStateSnapshot,
) -> VerificationOutcome {
    VerificationOutcome {
        op_id: intent.op_id.clone(),
        kind: intent.kind,
        classification: VerificationClass::Conflict,
        retry_allowed: false,
        requires_manual_reconciliation: true,
        backfilled_observed: false,
        detail: format!(
            "git conflict: expected tree={} dirty={:?}, actual ref={} tree={} dirty={:?}",
            exp.expected_tree_oid,
            exp.expected_dirty_files,
            actual.ref_oid,
            actual.tree_oid,
            actual.dirty_files
        ),
    }
}

fn unknown_outcome(intent: &OperationIntent, detail: &str) -> VerificationOutcome {
    VerificationOutcome {
        op_id: intent.op_id.clone(),
        kind: intent.kind,
        classification: VerificationClass::Unknown,
        retry_allowed: false,
        requires_manual_reconciliation: true,
        backfilled_observed: false,
        detail: detail.to_string(),
    }
}

fn read_file_state(path: &Path) -> Result<FileState, LightEditError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) {
                return Err(LightEditError::PathEscapesWorkspace {
                    path: path.display().to_string(),
                    reason: "target is a symlink or reparse point".to_string(),
                });
            }
            if !meta.is_file() {
                return Err(LightEditError::InvalidPath {
                    path: path.display().to_string(),
                    reason: "target exists but is not a regular file".to_string(),
                });
            }
            let bytes = fs::read(path).map_err(|e| LightEditError::Io {
                path: path.display().to_string(),
                reason: format!("failed to read file: {e}"),
            })?;
            Ok(FileState {
                existed: true,
                sha256: Some(sha256_hex(&bytes)),
                len: Some(bytes.len() as u64),
                readonly: Some(meta.permissions().readonly()),
                snapshot_bytes: Some(bytes),
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(FileState::absent()),
        Err(e) => Err(LightEditError::Io {
            path: path.display().to_string(),
            reason: format!("failed to stat file: {e}"),
        }),
    }
}

enum ReplaceStatus {
    Replaced,
    Conflict(FileState),
}

fn atomic_write_and_replace(
    sink: &dyn OperationIntentSink,
    intent: &OperationIntent,
    target: &Path,
    expected_pre: &FileState,
    bytes: &[u8],
    hook: &dyn FaultHook,
) -> Result<ReplaceStatus, LightEditError> {
    let parent = target.parent().ok_or_else(|| LightEditError::InvalidPath {
        path: target.display().to_string(),
        reason: "target path has no parent directory".to_string(),
    })?;
    if !parent.exists() {
        fs::create_dir_all(parent).map_err(|e| LightEditError::Io {
            path: parent.display().to_string(),
            reason: format!("failed to create parent directory: {e}"),
        })?;
    }

    let file_name = target
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("target");
    let temp_name = format!(".synoe.{file_name}.tmp.{}", Uuid::new_v4());
    let temp_path = parent.join(temp_name);

    let write_res = (|| -> io::Result<()> {
        let mut tmp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        tmp.write_all(bytes)?;
        tmp.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(LightEditError::TempWriteFailed {
            path: temp_path.display().to_string(),
            reason: err.to_string(),
        });
    }

    if let Err(detail) = hook.after_temp_write(intent, &temp_path) {
        // Leave temp artifact in place to accurately simulate mid-write crash before rename.
        return Err(LightEditError::FaultInjected {
            point: FaultPoint::AfterTempWrite,
            op_id: intent.op_id.clone(),
            detail,
        });
    }

    if let Some(conflict) = verify_after_temp_conflict(target, expected_pre)? {
        let _ = fs::remove_file(&temp_path);
        record_observed_checked(
            sink,
            OperationObserved {
                op_id: intent.op_id.clone(),
                status: ObservedStatus::Conflict,
                actual_post_state: Some(OperationState::File(FileState {
                    snapshot_bytes: None,
                    ..conflict.clone()
                })),
                detail: "concurrent modification detected before rename; temp cleaned".to_string(),
                observed_at_ms: now_epoch_ms(),
            },
        )?;
        return Ok(ReplaceStatus::Conflict(conflict));
    }

    if let Err(err) = fs::rename(&temp_path, target) {
        // Never delete the original target first; only remove our temp file and report failure.
        let _ = fs::remove_file(&temp_path);
        return Err(LightEditError::AtomicReplaceFailed {
            path: target.display().to_string(),
            reason: err.to_string(),
        });
    }

    Ok(ReplaceStatus::Replaced)
}

fn verify_after_temp_conflict(
    target: &Path,
    expected_pre: &FileState,
) -> Result<Option<FileState>, LightEditError> {
    let current = read_file_state(target)?;
    if current.existed != expected_pre.existed || current.sha256 != expected_pre.sha256 {
        Ok(Some(current))
    } else {
        Ok(None)
    }
}

fn record_observed_checked(
    sink: &dyn OperationIntentSink,
    observed: OperationObserved,
) -> Result<(), LightEditError> {
    sink.record_observed(&observed)
        .map_err(|reason| LightEditError::ObservedRecordFailed {
            op_id: observed.op_id,
            reason,
        })
}

fn build_unified_diff(rel_path: &str, before: &[u8], after: &[u8]) -> String {
    if before == after {
        return format!("--- a/{rel_path}\n+++ b/{rel_path}\n(no changes)\n");
    }
    let (Ok(before_text), Ok(after_text)) =
        (std::str::from_utf8(before), std::str::from_utf8(after))
    else {
        return format!(
            "--- a/{rel_path}\n+++ b/{rel_path}\nbinary content changed (before={} bytes, after={} bytes)\n",
            before.len(),
            after.len()
        );
    };
    let old_lines: Vec<&str> = before_text.lines().collect();
    let new_lines: Vec<&str> = after_text.lines().collect();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let ctx_start = prefix.saturating_sub(3);
    let old_ctx_end = (old_end + 3).min(old_lines.len());
    let new_ctx_end = (new_end + 3).min(new_lines.len());

    let old_count = old_ctx_end - ctx_start;
    let new_count = new_ctx_end - ctx_start;
    let old_start_hdr = if old_count == 0 { 0 } else { ctx_start + 1 };
    let new_start_hdr = if new_count == 0 { 0 } else { ctx_start + 1 };

    let mut out = format!(
        "--- a/{rel_path}\n+++ b/{rel_path}\n@@ -{old_start_hdr},{old_count} +{new_start_hdr},{new_count} @@\n"
    );
    for line in &old_lines[ctx_start..prefix] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[prefix..old_end] {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in &new_lines[prefix..new_end] {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[old_end..old_ctx_end] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn validate_git_ref(target_ref: &str) -> Result<(), LightEditError> {
    if target_ref.is_empty()
        || target_ref.starts_with('-')
        || target_ref
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(LightEditError::InvalidInput {
            reason: format!("invalid git ref `{target_ref}`"),
        });
    }
    Ok(())
}

fn validate_git_oid(oid: &str, label: &str) -> Result<(), LightEditError> {
    if oid.len() < 4 || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(LightEditError::InvalidInput {
            reason: format!("invalid git {label} `{oid}`"),
        });
    }
    Ok(())
}

fn recheck_unchanged_file_path(
    root: &Path,
    expected_rel_path: &str,
) -> Result<CanonicalWorkspacePath, LightEditError> {
    let canonical = canonicalize_workspace_path(root, expected_rel_path)?;
    if has_symlink_or_reparse_component(&canonical.workspace_root, expected_rel_path)? {
        return Err(LightEditError::PathEscapesWorkspace {
            path: expected_rel_path.to_string(),
            reason: "target path or ancestor is a symlink/reparse point".to_string(),
        });
    }
    if canonical.rel_path != expected_rel_path {
        return Err(LightEditError::PathEscapesWorkspace {
            path: expected_rel_path.to_string(),
            reason: format!(
                "target path drifted from `{expected_rel_path}` to `{}`",
                canonical.rel_path
            ),
        });
    }
    Ok(canonical)
}

fn has_symlink_or_reparse_component(root: &Path, rel_path: &str) -> Result<bool, LightEditError> {
    let mut current = root.to_path_buf();
    for seg in rel_path.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        current.push(seg);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return Ok(true);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(e) => {
                return Err(LightEditError::Io {
                    path: current.display().to_string(),
                    reason: format!("failed to inspect path metadata: {e}"),
                });
            }
        }
    }
    Ok(false)
}

fn git_head_symbolic_ref(repo_root: &Path) -> Result<Option<String>, LightEditError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()
        .map_err(|e| LightEditError::GitCommandFailed {
            command: "git symbolic-ref -q HEAD".to_string(),
            exit_code: None,
            stderr: e.to_string(),
        })?;
    if output.status.success() {
        Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ))
    } else if output.status.code() == Some(1) {
        // Detached HEAD returns exit code 1 with -q.
        Ok(None)
    } else {
        Err(LightEditError::GitCommandFailed {
            command: "git symbolic-ref -q HEAD".to_string(),
            exit_code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

fn head_matches_target_ref(head_symbolic_ref: Option<&str>, target_ref: &str) -> bool {
    target_ref == "HEAD" || head_symbolic_ref == Some(target_ref)
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<String, LightEditError> {
    let bytes = run_git_bytes(repo_root, args)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_git_bytes(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>, LightEditError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .map_err(|e| LightEditError::GitCommandFailed {
            command: format!("git {}", args.join(" ")),
            exit_code: None,
            stderr: e.to_string(),
        })?;
    if !output.status.success() {
        return Err(LightEditError::GitCommandFailed {
            command: format!("git {}", args.join(" ")),
            exit_code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(output.stdout)
}

fn parse_porcelain_dirty_paths(raw: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    let entries: Vec<&[u8]> = raw
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .collect();
    let mut i = 0;
    while i < entries.len() {
        let entry = entries[i];
        if entry.len() >= 4 && entry[2] == b' ' {
            let x = entry[0];
            let path = String::from_utf8_lossy(&entry[3..]).replace('\\', "/");
            paths.push(path);
            if matches!(x, b'R' | b'C') {
                i += 1;
            }
        }
        i += 1;
    }
    paths.sort();
    paths.dedup();
    paths
}

fn parse_post_commit_dirty_paths(raw: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    let entries: Vec<&[u8]> = raw
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .collect();
    let mut i = 0;
    while i < entries.len() {
        let entry = entries[i];
        if entry.len() >= 4 && entry[2] == b' ' {
            let x = entry[0];
            let y = entry[1];
            let is_untracked = x == b'?' && y == b'?';
            let has_unstaged = y != b' ';
            if is_untracked || has_unstaged {
                let path = String::from_utf8_lossy(&entry[3..]).replace('\\', "/");
                paths.push(path);
            }
            if matches!(x, b'R' | b'C') {
                i += 1;
            }
        }
        i += 1;
    }
    paths.sort();
    paths.dedup();
    paths
}

fn normalize_sorted_paths(paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = paths.iter().map(|p| p.replace('\\', "/")).collect();
    out.sort();
    out.dedup();
    out
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
