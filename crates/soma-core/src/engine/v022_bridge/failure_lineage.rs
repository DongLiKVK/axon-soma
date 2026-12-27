#![forbid(unsafe_code)]

//! Sanitized failure-lineage JSONL exporter compatible with `axon-rs/scripts/evolution/archive.mjs`.

use std::fs::{OpenOptions, create_dir_all};
use std::io::Write;
use std::path::Path;

use axon_memory::{TrajectoryEventKind, TrajectoryOutcomeEvent};
use axon_protocol::TrustTier;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

const DIAG_KEYS: &[&str] = &[
    "failure_class",
    "failureClass",
    "error_code",
    "errorCode",
    "code",
    "failure_signature",
    "failureSignature",
    "failure_reason",
    "failureReason",
    "error",
    "message",
    "reason",
    "summary",
];

fn is_terminal_failure_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "failed" | "timed_out" | "cancelled"
    )
}

fn category_error_code(cat: SomaFailureCategory) -> &'static str {
    match cat {
        SomaFailureCategory::Timeout => "timeout",
        SomaFailureCategory::ContextTruncated => "context_truncated",
        SomaFailureCategory::LockContention => "lock_contention",
        SomaFailureCategory::SandboxDenied => "sandbox_denied",
        SomaFailureCategory::EmptyReceipt => "empty_receipt",
        SomaFailureCategory::ProtocolError => "protocol_error",
        SomaFailureCategory::Other => "other",
    }
}

fn payload_scopes(payload: &Value) -> [Option<&Value>; 4] {
    [
        Some(payload),
        payload.get("job"),
        payload.get("result"),
        payload.get("error").filter(|v| v.is_object()),
    ]
}

fn extract_payload_str<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for scope in payload_scopes(payload).into_iter().flatten() {
        for &key in keys {
            if let Some(s) = scope
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s);
            }
        }
    }
    None
}

fn normalize_rel_paths(owned_files: &[String]) -> Vec<String> {
    owned_files
        .iter()
        .map(|s| s.trim().replace('\\', "/"))
        .filter(|s| !s.is_empty())
        .collect()
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Classifies a remote `:4771` subagent job failure into a [`SomaFailureCategory`].
#[must_use]
pub fn classify_remote_job_failure(status: &str, payload: &Value) -> SomaFailureCategory {
    let st = status.trim().to_ascii_lowercase();
    let mut parts = vec![st.as_str()];
    for scope in payload_scopes(payload).into_iter().flatten() {
        for &key in DIAG_KEYS {
            if let Some(s) = scope
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(s);
            }
        }
    }
    let text = parts.join(" ").to_ascii_lowercase();
    let truncated_flag = [Some(payload), payload.get("job"), payload.get("result")]
        .into_iter()
        .flatten()
        .any(|s| {
            s.get("output_truncated")
                .or_else(|| s.get("outputTruncated"))
                .and_then(Value::as_bool)
                == Some(true)
        });

    if st == "timed_out"
        || contains_any(
            &text,
            &["timed_out", "timed out", "timeout", "deadline exceeded"],
        )
    {
        SomaFailureCategory::Timeout
    } else if truncated_flag
        || contains_any(
            &text,
            &[
                "output_truncated",
                "context_truncated",
                "context truncated",
                "context_length",
                "context length",
                "max_tokens",
                "truncated",
            ],
        )
    {
        SomaFailureCategory::ContextTruncated
    } else if contains_any(
        &text,
        &[
            "lock_contention",
            "lock contention",
            "lock conflict",
            "file lock",
            "lock busy",
            "lock held",
            "owned_files_conflict",
            "owned_files conflict",
        ],
    ) {
        SomaFailureCategory::LockContention
    } else if contains_any(
        &text,
        &[
            "sandbox_denied",
            "sandbox denied",
            "l0_denied",
            "l0 denied",
            "l0_blocked",
            "l0 security",
            "tamper_vetoed",
            "policy_denied",
            "policy denied",
            "permission denied",
        ],
    ) || (text.contains("sandbox")
        && contains_any(
            &text,
            &["denied", "blocked", "rejected", "forbidden", "vetoed"],
        ))
    {
        SomaFailureCategory::SandboxDenied
    } else if contains_any(
        &text,
        &[
            "empty_receipt",
            "empty receipt",
            "no output",
            "empty output",
            "empty response",
        ],
    ) {
        SomaFailureCategory::EmptyReceipt
    } else if contains_any(
        &text,
        &[
            "protocol_error",
            "protocol error",
            "parse error",
            "invalid json",
            "json-rpc",
            "jsonrpc",
            "deserializ",
            "malformed",
            "unexpected eof",
            "schema error",
            "invalid response",
        ],
    ) {
        SomaFailureCategory::ProtocolError
    } else {
        SomaFailureCategory::Other
    }
}

/// Builds a sanitized [`SomaFailureLineageEvent`] from a terminal failed remote job payload.
#[must_use]
pub fn build_lineage_event_from_job(
    job_id: &str,
    status: &str,
    payload: &Value,
    owned_files: &[String],
    now_ms: u64,
) -> Option<SomaFailureLineageEvent> {
    if !is_terminal_failure_status(status) {
        return None;
    }
    let jid = job_id.trim();
    let st = status.trim().to_ascii_lowercase();
    let failure_class = classify_remote_job_failure(&st, payload);
    let failure_reason = extract_payload_str(
        payload,
        &[
            "failure_reason",
            "failureReason",
            "error",
            "reason",
            "message",
        ],
    )
    .map(str::to_string);
    let failure_signature = extract_payload_str(
        payload,
        &[
            "failure_signature",
            "failureSignature",
            "error_signature",
            "errorSignature",
        ],
    )
    .map(str::to_string)
    .or_else(|| {
        failure_reason
            .as_deref()
            .map(|s| s.chars().take(160).collect())
    })
    .unwrap_or_else(|| format!("subagent_{}:{st}", category_error_code(failure_class)));
    let target_module = normalize_rel_paths(owned_files)
        .into_iter()
        .next()
        .or_else(|| {
            extract_payload_str(
                payload,
                &[
                    "target_module",
                    "targetModule",
                    "module",
                    "filePath",
                    "file",
                ],
            )
            .map(|s| s.replace('\\', "/"))
        });
    let request_id = extract_payload_str(payload, &["request_id", "requestId"])
        .map(str::to_string)
        .or_else(|| (!jid.is_empty()).then(|| jid.to_string()));
    let slot_id = extract_payload_str(payload, &["slot_id", "slotId"]).map(str::to_string);
    let model = extract_payload_str(payload, &["model", "model_id", "modelId"]).map(str::to_string);
    let summary = extract_payload_str(
        payload,
        &["summary", "sanitized_summary", "sanitizedSummary"],
    )
    .map(str::to_string)
    .or_else(|| failure_reason.clone())
    .unwrap_or_else(|| format!("subagent job {jid} {st}: {failure_signature}"));

    sanitize_failure_event(&SomaFailureLineageEvent {
        schema_version: 1,
        source: "axon-soma".into(),
        failure_class,
        failure_signature,
        failure_reason,
        target_module,
        summary,
        sanitized_summary: String::new(),
        occurred_at_ms: now_ms,
        created_at_ms: now_ms,
        request_id,
        slot_id,
        model,
    })
    .ok()
}

/// Builds a downgraded [`TrajectoryOutcomeEvent`] (`TrustTier::Tool`) for a remote subagent outcome.
#[must_use]
pub fn build_trajectory_event_from_job(
    session_id: &str,
    job_id: &str,
    status: &str,
    payload: &Value,
    owned_files: &[String],
    now_ms: u64,
) -> Option<TrajectoryOutcomeEvent> {
    let (sid, jid) = (session_id.trim(), job_id.trim());
    if sid.is_empty() || jid.is_empty() {
        return None;
    }
    let norm_files = normalize_rel_paths(owned_files);
    if is_terminal_failure_status(status) {
        let lineage = build_lineage_event_from_job(jid, status, payload, owned_files, now_ms)?;
        let code = category_error_code(lineage.failure_class);
        let sig: String = lineage.failure_signature.chars().take(160).collect();
        let mut tags = vec![
            "subagent_failure".to_string(),
            format!("failure_class:{code}"),
            format!("job:{jid}"),
        ];
        tags.extend(norm_files.iter().take(4).map(|f| format!("owned_file:{f}")));
        return Some(TrajectoryOutcomeEvent {
            event_id: format!("subagent-fail:{sid}:{jid}"),
            session_id: sid.to_string(),
            turn_index: 0,
            timestamp_ms: now_ms,
            kind: TrajectoryEventKind::ToolFailure,
            tool_name: Some("delegate_subagent".to_string()),
            error_code: code.to_string(),
            error_signature: sig,
            resolution_hint: None,
            source_trust_tier: TrustTier::Tool,
            evidence_ref: format!(
                "subagent_job:{jid}/status:{}",
                status.trim().to_ascii_lowercase()
            ),
            tags,
        });
    }
    if status.trim().eq_ignore_ascii_case("completed") {
        let prior = payload
            .get("prior_failure")
            .or_else(|| payload.get("priorFailure"))
            .filter(|v| v.is_object())?;
        let raw_sig = prior
            .get("error_signature")
            .or_else(|| prior.get("errorSignature"))
            .and_then(Value::as_str)?;
        let sig: String = redact_sensitive_text(raw_sig.trim())
            .chars()
            .take(160)
            .collect();
        if sig.trim().is_empty() {
            return None;
        }
        let error_code = prior
            .get("error_code")
            .or_else(|| prior.get("errorCode"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("other")
            .to_ascii_lowercase();
        let prior_note = prior
            .get("job_id")
            .or_else(|| prior.get("jobId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|id| format!(" ({id})"))
            .unwrap_or_default();
        let target_desc = if norm_files.is_empty() {
            "delegated scope".to_string()
        } else {
            norm_files.join(", ")
        };
        let mut tags = vec![
            "subagent_recovery".to_string(),
            "retry_recovered".to_string(),
            format!("job:{jid}"),
        ];
        tags.extend(norm_files.iter().take(4).map(|f| format!("owned_file:{f}")));
        return Some(TrajectoryOutcomeEvent {
            event_id: format!("subagent-recover:{sid}:{jid}"),
            session_id: sid.to_string(),
            turn_index: 0,
            timestamp_ms: now_ms,
            kind: TrajectoryEventKind::RetryRecovered,
            tool_name: Some("delegate_subagent".to_string()),
            error_code,
            error_signature: sig,
            resolution_hint: Some(format!(
                "subagent job {jid} completed after prior failure{prior_note} on {target_desc}"
            )),
            source_trust_tier: TrustTier::Tool,
            evidence_ref: format!("subagent_job:{jid}/recovered"),
            tags,
        });
    }
    None
}
