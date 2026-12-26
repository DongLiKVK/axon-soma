#![forbid(unsafe_code)]

//! Sanitized failure-lineage JSONL exporter compatible with `axon-rs/scripts/evolution/archive.mjs`.

use std::fs::{OpenOptions, create_dir_all};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::SomaError;

/// Failure category exported for `axon-rs` evolution diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SomaFailureCategory {
    Timeout,
    ContextTruncated,
    LockContention,
    SandboxDenied,
    EmptyReceipt,
    ProtocolError,
    Other,
}

/// JSONL record compatible with `axon-rs/scripts/evolution/archive.mjs` `loadFailuresFromJsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SomaFailureLineageEvent {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub source: String,
    pub failure_class: SomaFailureCategory,
    pub failure_signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_module: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub sanitized_summary: String,
    pub occurred_at_ms: u64,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

const SECRET_KEYS: &[&str] = &[
    "authorization",
    "access_token",
    "auth_token",
    "api_key",
    "api-key",
    "apikey",
    "password",
    "passwd",
    "secret",
    "token",
];

const SECRET_PREFIXES: &[&str] = &[
    "github_pat_",
    "mdcg1.",
    "xoxb-",
    "xoxp-",
    "ghp_",
    "gho_",
    "AIza",
    "sk-",
    "sk_",
    "pk-",
    "tk_",
];

fn is_tok_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric() && bytes[idx - 1] != b'_'
}

fn match_ascii_ci(bytes: &[u8], idx: usize, pat: &str) -> bool {
    bytes
        .get(idx..idx + pat.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(pat.as_bytes()))
}

fn consume_secret_val(bytes: &[u8], mut i: usize) -> usize {
    if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
        let quote = bytes[i];
        i += 1;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        return (i + usize::from(i < bytes.len())).min(bytes.len());
    }
    while i < bytes.len()
        && !matches!(
            bytes[i],
            b' ' | b'\t' | b',' | b';' | b'&' | b')' | b']' | b'}' | b'"' | b'\''
        )
    {
        i += 1;
    }
    i
}

/// Pure-Rust, UTF-8-safe redactor stripping control newlines, PEM headers, bearer tokens, and secrets.
#[must_use]
pub fn redact_sensitive_text(input: &str) -> String {
    let flat: String = input
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\0') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let bytes = flat.as_bytes();
    let mut out = String::with_capacity(flat.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] >= 0x80 {
            if let Some(ch) = flat[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if match_ascii_ci(bytes, i, "-----begin ")
            && let Some(hdr_rel) = flat[i + 11..].find("-----")
        {
            let after_hdr = i + 11 + hdr_rel + 5;
            let stop = flat[after_hdr..]
                .to_ascii_lowercase()
                .find("-----end ")
                .and_then(|e| {
                    let tail = after_hdr + e + 9;
                    flat[tail..].find("-----").map(|k| tail + k + 5)
                })
                .unwrap_or(after_hdr);
            out.push_str("[REDACTED_PEM]");
            i = stop;
            continue;
        }
        if is_tok_boundary(bytes, i)
            && match_ascii_ci(bytes, i, "bearer")
            && bytes.get(i + 6).is_some_and(|b| matches!(b, b' ' | b'\t'))
        {
            let mut j = i + 6;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            let end = consume_secret_val(bytes, j);
            if end > j {
                out.push_str("Bearer [REDACTED]");
                i = end;
                continue;
            }
        }
        if is_tok_boundary(bytes, i)
            && let Some(key) = SECRET_KEYS.iter().find(|k| match_ascii_ci(bytes, i, k))
        {
            let mut j = i + key.len();
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b'=' | b':') {
                j += 1;
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                for scheme in ["bearer", "basic"] {
                    if match_ascii_ci(bytes, j, scheme)
                        && bytes
                            .get(j + scheme.len())
                            .is_some_and(|b| matches!(b, b' ' | b'\t'))
                    {
                        j += scheme.len();
                        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                            j += 1;
                        }
                        break;
                    }
                }
                let end = consume_secret_val(bytes, j);
                out.push_str(&flat[i..i + key.len()]);
                out.push_str("=[REDACTED]");
                i = end;
                continue;
            }
        }
        if is_tok_boundary(bytes, i)
            && let Some(pref) = SECRET_PREFIXES
                .iter()
                .find(|p| bytes.get(i..i + p.len()).is_some_and(|s| s == p.as_bytes()))
        {
            let mut j = i + pref.len();
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric()
                    || matches!(bytes[j], b'.' | b'_' | b'-' | b'+' | b'/' | b'='))
            {
                j += 1;
            }
            if j > i + pref.len() {
                out.push_str("[REDACTED]");
                i = j;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn redact_opt(raw: Option<&str>) -> Option<String> {
    raw.map(|s| redact_sensitive_text(s.trim()))
        .filter(|s| !s.is_empty())
}

/// Validates and sanitizes a [`SomaFailureLineageEvent`] before persistence.
pub fn sanitize_failure_event(
    event: &SomaFailureLineageEvent,
) -> Result<SomaFailureLineageEvent, SomaError> {
    let failure_signature = redact_sensitive_text(event.failure_signature.trim());
    let summary = redact_sensitive_text(event.summary.trim());
    if failure_signature.trim().is_empty() || summary.trim().is_empty() {
        return Err(SomaError::InvalidRequest(
            "failure_signature and summary must not be empty".into(),
        ));
    }
    let sanitized_summary = if event.sanitized_summary.trim().is_empty() {
        summary.clone()
    } else {
        redact_sensitive_text(event.sanitized_summary.trim())
    };
    let source = if event.source.trim().is_empty() {
        "axon-soma".into()
    } else {
        redact_sensitive_text(event.source.trim())
    };
    let target_module = event
        .target_module
        .as_deref()
        .map(|m| redact_sensitive_text(&m.trim().replace('\\', "/")))
        .filter(|s| !s.is_empty());
    Ok(SomaFailureLineageEvent {
        schema_version: if event.schema_version == 0 {
            1
        } else {
            event.schema_version
        },
        source,
        failure_class: event.failure_class,
        failure_signature,
        failure_reason: redact_opt(event.failure_reason.as_deref()),
        target_module,
        summary,
        sanitized_summary,
        occurred_at_ms: event.occurred_at_ms,
        created_at_ms: if event.created_at_ms == 0 {
            event.occurred_at_ms
        } else {
            event.created_at_ms
        },
        request_id: redact_opt(event.request_id.as_deref()),
        slot_id: redact_opt(event.slot_id.as_deref()),
        model: redact_opt(event.model.as_deref()),
    })
}

/// Sanitizes and appends one single-line JSONL record compatible with `archive.mjs`.
pub fn append_failure_lineage_jsonl(
    path: &Path,
    event: &SomaFailureLineageEvent,
) -> Result<SomaFailureLineageEvent, SomaError> {
    let clean = sanitize_failure_event(event)?;
    let line =
        serde_json::to_string(&clean).map_err(|e| SomaError::Serialization(e.to_string()))?;
    if line.contains(['\n', '\r']) {
        return Err(SomaError::Serialization(
            "serialized JSONL record contains newline".into(),
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all(parent)
            .map_err(|e| SomaError::Io(format!("failed creating JSONL dir: {e}")))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| SomaError::Io(format!("failed opening JSONL file: {e}")))?;
    file.write_all(line.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.flush())
        .map_err(|e| SomaError::Io(format!("failed appending JSONL record: {e}")))?;
    Ok(clean)
}
