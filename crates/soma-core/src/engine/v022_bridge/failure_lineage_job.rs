#![forbid(unsafe_code)]

//! Remote `:4771` subagent failure classification and lineage/trajectory event builders.

use axon_memory::{TrajectoryEventKind, TrajectoryOutcomeEvent};
use axon_protocol::TrustTier;
use serde_json::Value;

use super::failure_lineage::{
    SomaFailureCategory, SomaFailureLineageEvent, redact_sensitive_text, sanitize_failure_event,
};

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
