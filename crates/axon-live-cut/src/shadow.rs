use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use axon_protocol::{SegmentKind, sha256_hex};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::LiveCutError;

pub const DEFAULT_SHADOW_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowKind {
    Ingress,
    Cut,
    Fold,
}

impl ShadowKind {
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Ingress => "ingress",
            Self::Cut => "cut",
            Self::Fold => "fold",
        }
    }

    fn from_prefix(prefix: &str) -> Option<Self> {
        match prefix {
            "ingress" => Some(Self::Ingress),
            "cut" => Some(Self::Cut),
            "fold" => Some(Self::Fold),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowCatalogEntry {
    pub segment_id: String,
    pub kind: SegmentKind,
    pub line_start: usize,
    pub line_end: usize,
    pub byte_len: usize,
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowRecord {
    pub ref_id: String,
    pub kind: ShadowKind,
    pub session_id: String,
    pub created_at_ms: u64,
    pub sha256: String,
    pub byte_len: usize,
    pub title: String,
    #[serde(default)]
    pub catalog: Vec<ShadowCatalogEntry>,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowFindHit {
    pub ref_id: String,
    pub kind: ShadowKind,
    pub line_number: usize,
    pub line: String,
}

#[derive(Debug, Clone)]
pub struct ShadowVault {
    session_dir: PathBuf,
    session_id: String,
    max_bytes: u64,
}

impl ShadowVault {
    pub fn open(data_dir: &Path, session_id: &str, max_bytes: u64) -> Result<Self, LiveCutError> {
        validate_slug(session_id, "session_id")?;
        if max_bytes == 0 {
            return Err(LiveCutError::ShadowWriteFailed(
                "max_bytes must be positive".to_string(),
            ));
        }

        let session_dir = data_dir.join("shadow").join(session_id);
        fs::create_dir_all(&session_dir).map_err(|err| {
            LiveCutError::ShadowWriteFailed(format!(
                "failed to create shadow directory '{}': {err}",
                session_dir.display()
            ))
        })?;

        Ok(Self {
            session_dir,
            session_id: session_id.to_string(),
            max_bytes,
        })
    }

    #[must_use]
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub const fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn put(
        &self,
        kind: ShadowKind,
        id: &str,
        title: impl Into<String>,
        content: &str,
        catalog: Vec<ShadowCatalogEntry>,
        created_at_ms: u64,
    ) -> Result<String, LiveCutError> {
        if !is_safe_slug(id) {
            return Err(LiveCutError::ShadowWriteFailed(format!(
                "invalid shadow record id: '{id}'"
            )));
        }

        let ref_id = format!("{}:{id}", kind.prefix());
        let sha256 = sha256_hex(content.as_bytes());
        let record = ShadowRecord {
            ref_id: ref_id.clone(),
            kind,
            session_id: self.session_id.clone(),
            created_at_ms,
            sha256: sha256.clone(),
            byte_len: content.len(),
            title: title.into(),
            catalog,
            content: content.to_string(),
        };

        let json_bytes = serde_json::to_vec(&record).map_err(|err| {
            LiveCutError::ShadowWriteFailed(format!("failed to serialize shadow record: {err}"))
        })?;

        let tmp_name = format!(".tmp-{}.json", Uuid::new_v4().simple());
        let tmp_path = self.session_dir.join(&tmp_name);
        let target_name = format!("{}_{id}.json", kind.prefix());
        let target_path = self.session_dir.join(&target_name);

        let write_result = (|| -> Result<(), LiveCutError> {
            let mut file = File::create(&tmp_path).map_err(|err| {
                LiveCutError::ShadowWriteFailed(format!(
                    "failed to create temp shadow file '{}': {err}",
                    tmp_path.display()
                ))
            })?;
            file.write_all(&json_bytes).map_err(|err| {
                LiveCutError::ShadowWriteFailed(format!(
                    "failed to write temp shadow file '{}': {err}",
                    tmp_path.display()
                ))
            })?;
            file.sync_all().map_err(|err| {
                LiveCutError::ShadowWriteFailed(format!(
                    "failed to fsync temp shadow file '{}': {err}",
                    tmp_path.display()
                ))
            })?;
            drop(file);

            // Re-read and verify SHA-256 before promoting atomically.
            let read_back_bytes = fs::read(&tmp_path).map_err(|err| {
                LiveCutError::ShadowWriteFailed(format!(
                    "failed to re-read temp shadow file '{}': {err}",
                    tmp_path.display()
                ))
            })?;
            let read_back: ShadowRecord =
                serde_json::from_slice(&read_back_bytes).map_err(|err| {
                    LiveCutError::ShadowWriteFailed(format!(
                        "failed to parse re-read temp shadow file '{}': {err}",
                        tmp_path.display()
                    ))
                })?;
            let verified_sha = sha256_hex(read_back.content.as_bytes());
            if verified_sha != sha256 || read_back.sha256 != sha256 {
                return Err(LiveCutError::ShadowWriteFailed(format!(
                    "SHA-256 verification mismatch on temp shadow file '{}'",
                    tmp_path.display()
                )));
            }

            if let Err(first_err) = fs::rename(&tmp_path, &target_path) {
                // On Windows, rename fails if the target already exists.
                if target_path.exists() {
                    fs::remove_file(&target_path).map_err(|err| {
                        LiveCutError::ShadowWriteFailed(format!(
                            "failed to remove existing shadow file '{}': {err}",
                            target_path.display()
                        ))
                    })?;
                    fs::rename(&tmp_path, &target_path).map_err(|err| {
                        LiveCutError::ShadowWriteFailed(format!(
                            "failed to rename shadow file '{}' -> '{}': {err}",
                            tmp_path.display(),
                            target_path.display()
                        ))
                    })?;
                } else {
                    return Err(LiveCutError::ShadowWriteFailed(format!(
                        "failed to rename shadow file '{}' -> '{}': {first_err}",
                        tmp_path.display(),
                        target_path.display()
                    )));
                }
            }

            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        self.evict_oldest_if_needed(&target_path)?;
        Ok(ref_id)
    }

    pub fn find(
        &self,
        query: &str,
        case_sensitive: bool,
        max_hits: usize,
        max_hits_per_entry: usize,
    ) -> Result<Vec<ShadowFindHit>, LiveCutError> {
        if query.is_empty() || max_hits == 0 || max_hits_per_entry == 0 {
            return Ok(Vec::new());
        }

        let needle_lower = if case_sensitive {
            String::new()
        } else {
            query.to_lowercase()
        };

        let mut files = self.list_record_files()?;
        files.sort();

        let mut hits = Vec::new();
        for path in files {
            if hits.len() >= max_hits {
                break;
            }
            let record = load_and_verify_record(&path)?;
            let mut entry_hits = 0usize;
            for (idx, line) in record.content.lines().enumerate() {
                if hits.len() >= max_hits || entry_hits >= max_hits_per_entry {
                    break;
                }
                let matched = if case_sensitive {
                    line.contains(query)
                } else {
                    line.to_lowercase().contains(&needle_lower)
                };
                if matched {
                    hits.push(ShadowFindHit {
                        ref_id: record.ref_id.clone(),
                        kind: record.kind,
                        line_number: idx + 1,
                        line: line.to_string(),
                    });
                    entry_hits += 1;
                }
            }
        }

        Ok(hits)
    }

    pub fn read(
        &self,
        target: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        max_bytes: usize,
    ) -> Result<String, LiveCutError> {
        reject_unsafe_target_chars(target)?;

        if target == "fold:index" {
            return self.read_fold_index(max_bytes);
        }

        if let Some(rest) = target.strip_prefix("fold:")
            && let Some(id) = rest.strip_suffix(":catalog")
        {
            validate_slug(id, "fold_id")?;
            return self.read_fold_catalog(id, max_bytes);
        }

        let (base_ref, frag_start, frag_end) = parse_ref_and_line_fragment(target)?;
        let Some((prefix, id)) = base_ref.split_once(':') else {
            return Err(LiveCutError::InvalidShadowRef(format!(
                "shadow ref '{target}' must have form '<kind>:<id>'"
            )));
        };
        if id.contains(':') {
            return Err(LiveCutError::InvalidShadowRef(format!(
                "invalid shadow ref '{target}'"
            )));
        }
        let kind = ShadowKind::from_prefix(prefix).ok_or_else(|| {
            LiveCutError::InvalidShadowRef(format!("unknown shadow ref prefix '{prefix}'"))
        })?;
        validate_slug(id, "record_id")?;

        let path = self
            .session_dir
            .join(format!("{}_{id}.json", kind.prefix()));
        let record = load_and_verify_record(&path)?;

        let effective_start = start_line.or(frag_start).unwrap_or(1).max(1);
        let effective_end = end_line.or(frag_end).unwrap_or(usize::MAX);
        if effective_end < effective_start {
            return Err(LiveCutError::InvalidShadowRef(format!(
                "end_line ({effective_end}) must be >= start_line ({effective_start})"
            )));
        }

        let mut out = String::new();
        for (idx, line) in record.content.lines().enumerate() {
            let line_no = idx + 1;
            if line_no < effective_start {
                continue;
            }
            if line_no > effective_end {
                break;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{line_no}: {line}"));
        }

        Ok(truncate_utf8_bytes(&out, max_bytes))
    }

    fn read_fold_index(&self, max_bytes: usize) -> Result<String, LiveCutError> {
        let files = self.list_record_files()?;
        let mut folds = Vec::new();
        for path in files {
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !file_name.starts_with("fold_") {
                continue;
            }
            let record = load_and_verify_record(&path)?;
            if record.kind == ShadowKind::Fold {
                folds.push(record);
            }
        }
        folds.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.ref_id.cmp(&b.ref_id))
        });

        let mut out = format!("[fold:index count={}]", folds.len());
        for rec in &folds {
            out.push('\n');
            out.push_str(&format!(
                "- {} | title={} | created_at_ms={} | byte_len={} | catalog_entries={}",
                rec.ref_id,
                rec.title,
                rec.created_at_ms,
                rec.byte_len,
                rec.catalog.len()
            ));
        }

        Ok(truncate_utf8_bytes(&out, max_bytes))
    }

    fn read_fold_catalog(&self, id: &str, max_bytes: usize) -> Result<String, LiveCutError> {
        let path = self.session_dir.join(format!("fold_{id}.json"));
        let record = load_and_verify_record(&path)?;

        let mut out = format!(
            "[fold:{id}:catalog title={} entries={} byte_len={}]",
            record.title,
            record.catalog.len(),
            record.byte_len
        );
        for entry in &record.catalog {
            out.push('\n');
            out.push_str(&format!(
                "- {} ({:?}) L{}-L{} ({} bytes): {}",
                entry.segment_id,
                entry.kind,
                entry.line_start,
                entry.line_end,
                entry.byte_len,
                entry.preview
            ));
        }

        Ok(truncate_utf8_bytes(&out, max_bytes))
    }

    fn list_record_files(&self) -> Result<Vec<PathBuf>, LiveCutError> {
        let entries = fs::read_dir(&self.session_dir).map_err(|err| {
            LiveCutError::ShadowReadFailed(format!(
                "failed to list shadow directory '{}': {err}",
                self.session_dir.display()
            ))
        })?;

        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| {
                LiveCutError::ShadowReadFailed(format!(
                    "failed to read shadow directory entry: {err}"
                ))
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with(".tmp-") || !name.ends_with(".json") {
                continue;
            }
            files.push(path);
        }

        Ok(files)
    }

    fn evict_oldest_if_needed(&self, protected_path: &Path) -> Result<(), LiveCutError> {
        let files = self.list_record_files().map_err(|err| {
            LiveCutError::ShadowWriteFailed(format!(
                "failed to scan shadow dir for eviction: {err}"
            ))
        })?;

        let mut items: Vec<(u64, String, PathBuf, u64)> = Vec::with_capacity(files.len());
        let mut total_bytes: u64 = 0;

        for path in files {
            let meta = fs::metadata(&path).map_err(|err| {
                LiveCutError::ShadowWriteFailed(format!(
                    "failed to stat shadow file '{}': {err}",
                    path.display()
                ))
            })?;
            let file_len = meta.len();
            total_bytes = total_bytes.saturating_add(file_len);

            let created_at_ms = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ShadowRecord>(&bytes).ok())
                .map_or(0, |rec| rec.created_at_ms);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            items.push((created_at_ms, name, path, file_len));
        }

        if total_bytes <= self.max_bytes {
            return Ok(());
        }

        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        for (_created_at_ms, _name, path, file_len) in items {
            if total_bytes <= self.max_bytes {
                break;
            }
            if path == protected_path {
                continue;
            }
            fs::remove_file(&path).map_err(|err| {
                LiveCutError::ShadowWriteFailed(format!(
                    "failed to evict old shadow file '{}': {err}",
                    path.display()
                ))
            })?;
            total_bytes = total_bytes.saturating_sub(file_len);
        }

        Ok(())
    }
}

fn load_and_verify_record(path: &Path) -> Result<ShadowRecord, LiveCutError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(LiveCutError::ShadowNotFound(format!(
                "shadow record not found: '{}'",
                path.display()
            )));
        }
        Err(err) => {
            return Err(LiveCutError::ShadowReadFailed(format!(
                "failed to read shadow file '{}': {err}",
                path.display()
            )));
        }
    };

    let record: ShadowRecord = serde_json::from_slice(&bytes).map_err(|err| {
        LiveCutError::ShadowReadFailed(format!(
            "corrupted shadow record '{}': {err}",
            path.display()
        ))
    })?;

    let computed = sha256_hex(record.content.as_bytes());
    if computed != record.sha256 {
        return Err(LiveCutError::ShadowReadFailed(format!(
            "SHA-256 tamper detected for shadow ref '{}' (expected {}, got {computed})",
            record.ref_id, record.sha256
        )));
    }

    Ok(record)
}

fn is_safe_slug(input: &str) -> bool {
    !input.is_empty()
        && input
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_slug(input: &str, label: &str) -> Result<(), LiveCutError> {
    if !is_safe_slug(input) {
        return Err(LiveCutError::InvalidShadowRef(format!(
            "invalid {label} '{input}': must be non-empty ASCII alphanumeric, '-', or '_'"
        )));
    }
    Ok(())
}

fn reject_unsafe_target_chars(target: &str) -> Result<(), LiveCutError> {
    if target.is_empty()
        || target.contains('/')
        || target.contains('\\')
        || target.contains("..")
        || target.contains('\0')
        || target.chars().any(char::is_whitespace)
    {
        return Err(LiveCutError::InvalidShadowRef(format!(
            "unsafe shadow target '{target}'"
        )));
    }
    Ok(())
}

fn parse_ref_and_line_fragment(
    target: &str,
) -> Result<(&str, Option<usize>, Option<usize>), LiveCutError> {
    let Some((base, frag)) = target.split_once('#') else {
        return Ok((target, None, None));
    };
    if frag.contains('#') {
        return Err(LiveCutError::InvalidShadowRef(format!(
            "invalid line fragment in '{target}'"
        )));
    }

    if let Some((start_str, end_str)) = frag.split_once('-') {
        let start = parse_line_marker(start_str, target)?;
        let end = parse_line_marker(end_str, target)?;
        if end < start {
            return Err(LiveCutError::InvalidShadowRef(format!(
                "invalid line range in '{target}': end < start"
            )));
        }
        Ok((base, Some(start), Some(end)))
    } else {
        let line = parse_line_marker(frag, target)?;
        Ok((base, Some(line), Some(line)))
    }
}

fn parse_line_marker(token: &str, full_target: &str) -> Result<usize, LiveCutError> {
    let Some(digits) = token.strip_prefix('L') else {
        return Err(LiveCutError::InvalidShadowRef(format!(
            "invalid line marker '{token}' in '{full_target}'"
        )));
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LiveCutError::InvalidShadowRef(format!(
            "invalid line number '{token}' in '{full_target}'"
        )));
    }
    let num = digits.parse::<usize>().map_err(|_| {
        LiveCutError::InvalidShadowRef(format!("line number overflow in '{full_target}'"))
    })?;
    if num == 0 {
        return Err(LiveCutError::InvalidShadowRef(format!(
            "line number must be >= 1 in '{full_target}'"
        )));
    }
    Ok(num)
}

pub(crate) fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
}

pub(crate) fn tail_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    input[start..].to_string()
}
