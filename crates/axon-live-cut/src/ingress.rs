use serde::{Deserialize, Serialize};

use crate::shadow::{ShadowKind, ShadowVault, tail_utf8_bytes, truncate_utf8_bytes};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressPolicy {
    pub default_offload_tokens: u64,
    pub read_file_offload_tokens: u64,
    pub failed_tool_offload_tokens: u64,
    pub preview_head_bytes: usize,
    pub preview_tail_bytes: usize,
    pub failed_preview_max_bytes: usize,
    pub chars_per_token: u64,
}

impl Default for IngressPolicy {
    fn default() -> Self {
        Self {
            default_offload_tokens: 2_500,
            read_file_offload_tokens: 12_000,
            failed_tool_offload_tokens: 8_000,
            preview_head_bytes: 1_536,
            preview_tail_bytes: 1_536,
            failed_preview_max_bytes: 6_144,
            chars_per_token: 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressOffloadOutcome {
    pub content: String,
    pub offloaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_ref: Option<String>,
    pub is_failure: bool,
    pub estimated_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fail_closed_reason: Option<String>,
}

#[must_use]
pub fn detect_tool_failure(ok: bool, error: Option<&str>, content: &str) -> bool {
    if !ok || error.is_some() {
        return true;
    }
    if has_nonzero_exit_code(content) {
        return true;
    }
    content.contains("[stderr]")
        || content.contains("panicked at")
        || content.contains("error[E")
        || content.contains("FAILED")
        || content.contains("Traceback")
}

#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn offload_tool_output(
    vault: Option<&ShadowVault>,
    call_id: &str,
    tool_name: &str,
    ok: bool,
    error: Option<&str>,
    raw_content: &str,
    policy: &IngressPolicy,
    now_ms: u64,
) -> IngressOffloadOutcome {
    let chars_per_token = policy.chars_per_token.max(1);
    let estimated_tokens = (raw_content.chars().count() as u64).div_ceil(chars_per_token);
    let is_failure = detect_tool_failure(ok, error, raw_content);

    let detected_kind = crate::condenser::detect_output_kind(tool_name, raw_content);
    let base_threshold = if tool_name == "read_file" {
        policy.read_file_offload_tokens
    } else {
        policy.default_offload_tokens
    };
    let effective_threshold = if is_failure {
        base_threshold.max(policy.failed_tool_offload_tokens)
    } else {
        base_threshold
    };

    let should_condense_structured = tool_name != "read_file"
        && detected_kind != crate::condenser::OutputKind::Generic
        && estimated_tokens > base_threshold.min(500)
        && crate::condenser::condense_tool_output(tool_name, raw_content, raw_content.len())
            .is_some_and(|c| c.compression_ratio_pct >= 30);

    if estimated_tokens <= effective_threshold && !should_condense_structured {
        return IngressOffloadOutcome {
            content: raw_content.to_string(),
            offloaded: false,
            shadow_ref: None,
            is_failure,
            estimated_tokens,
            fail_closed_reason: None,
        };
    }

    let Some(vault) = vault else {
        return IngressOffloadOutcome {
            content: raw_content.to_string(),
            offloaded: false,
            shadow_ref: None,
            is_failure,
            estimated_tokens,
            fail_closed_reason: Some("shadow_vault_unavailable".to_string()),
        };
    };

    let title = format!("ingress:{tool_name}:{call_id}");
    let shadow_ref = match vault.put(
        ShadowKind::Ingress,
        call_id,
        title,
        raw_content,
        Vec::new(),
        now_ms,
    ) {
        Ok(ref_id) => ref_id,
        Err(err) => {
            return IngressOffloadOutcome {
                content: raw_content.to_string(),
                offloaded: false,
                shadow_ref: None,
                is_failure,
                estimated_tokens,
                fail_closed_reason: Some(format!("shadow_write_failed: {err}")),
            };
        }
    };

    let preview = if tool_name != "read_file"
        && detected_kind != crate::condenser::OutputKind::Generic
        && let Some(condensed_preview) = build_condensed_preview(
            tool_name,
            error,
            raw_content,
            &shadow_ref,
            is_failure,
            policy,
            estimated_tokens,
        ) {
        condensed_preview
    } else if is_failure {
        build_failed_preview(
            tool_name,
            error,
            raw_content,
            &shadow_ref,
            policy.failed_preview_max_bytes,
            estimated_tokens,
        )
    } else {
        build_normal_preview(
            tool_name,
            raw_content,
            &shadow_ref,
            policy.preview_head_bytes,
            policy.preview_tail_bytes,
            estimated_tokens,
        )
    };

    IngressOffloadOutcome {
        content: preview,
        offloaded: true,
        shadow_ref: Some(shadow_ref),
        is_failure,
        estimated_tokens,
        fail_closed_reason: None,
    }
}

pub(crate) fn extract_failure_diagnostic_lines(content: &str) -> Vec<String> {
    let mut diagnostics = Vec::new();
    let mut in_stderr = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.contains("[stderr]") {
            in_stderr = true;
            diagnostics.push(line.to_string());
            continue;
        }
        if in_stderr {
            if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed != "[stderr]" {
                in_stderr = false;
            } else {
                diagnostics.push(line.to_string());
                continue;
            }
        }
        if has_nonzero_exit_code(line)
            || line.contains("exit_code=")
            || line.contains("panicked at")
            || line.contains("error[E")
            || line.contains("FAILED")
            || line.contains("Traceback")
            || line.contains("error:")
            || line.contains("ERROR")
        {
            diagnostics.push(line.to_string());
        }
    }

    diagnostics
}

fn has_nonzero_exit_code(text: &str) -> bool {
    let mut rest = text;
    while let Some(idx) = rest.find("exit_code=") {
        let after = &rest[idx + "exit_code=".len()..];
        let mut chars = after.chars().peekable();
        let mut num_str = String::new();
        if let Some(&'-') = chars.peek() {
            num_str.push('-');
            chars.next();
        }
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_digit() {
                num_str.push(ch);
                chars.next();
            } else {
                break;
            }
        }
        if let Ok(code) = num_str.parse::<i64>()
            && code != 0
        {
            return true;
        }
        rest = after;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn build_condensed_preview(
    tool_name: &str,
    error: Option<&str>,
    raw_content: &str,
    shadow_ref: &str,
    is_failure: bool,
    policy: &IngressPolicy,
    estimated_tokens: u64,
) -> Option<String> {
    let preview_cap = if is_failure {
        policy.failed_preview_max_bytes
    } else {
        policy
            .preview_head_bytes
            .saturating_add(policy.preview_tail_bytes)
            .max(2048)
    };
    let kind = crate::condenser::detect_output_kind(tool_name, raw_content);
    let kind_label = kind.as_str();
    let total_lines = raw_content.lines().count();
    let err_line = error
        .map(|msg| format!("\nerror: {msg}"))
        .unwrap_or_default();
    let footer = if kind == crate::condenser::OutputKind::GitDiff {
        format!(
            "\n[Shadow recall: context_recall(action=\"read\", target=\"{shadow_ref}#L<start>-L<end>\") or shadow_read(\"{shadow_ref}\") for full verbatim diff]"
        )
    } else {
        format!(
            "\n[Shadow recall: context_recall(action=\"read\", target=\"{shadow_ref}\") or shadow_read(\"{shadow_ref}\") for full verbatim output]"
        )
    };
    let status_tag = if is_failure { " | FAILED" } else { "" };
    let header_reserve = 192 + err_line.len() + footer.len();
    let body_budget = preview_cap.saturating_sub(header_reserve);
    if body_budget == 0 {
        return None;
    }

    let condensed = crate::condenser::condense_tool_output(tool_name, raw_content, body_budget)?;
    if condensed.condensed_bytes >= raw_content.len() {
        return None;
    }

    let header = format!(
        "[INGRESS-CONDENSED | kind={kind_label} | tool={tool_name}{status_tag} | raw_bytes={} condensed_bytes={} saved={}% lines={total_lines} est_tokens={estimated_tokens}]",
        condensed.original_bytes, condensed.condensed_bytes, condensed.compression_ratio_pct
    );
    let overhead = header
        .len()
        .saturating_add(err_line.len())
        .saturating_add(footer.len())
        .saturating_add(1);
    if overhead >= preview_cap {
        return None;
    }
    let final_body_budget = preview_cap - overhead;
    let body = truncate_utf8_bytes(&condensed.condensed, final_body_budget);
    Some(format!("{header}{err_line}\n{body}{footer}"))
}

fn build_failed_preview(
    tool_name: &str,
    error: Option<&str>,
    raw_content: &str,
    shadow_ref: &str,
    max_bytes: usize,
    estimated_tokens: u64,
) -> String {
    let total_lines = raw_content.lines().count();
    let header = format!(
        "[INGRESS-OFFLOAD | FAILED TOOL={tool_name} | bytes={} lines={} est_tokens={estimated_tokens}]",
        raw_content.len(),
        total_lines
    );
    let footer = format!(
        "\n[Shadow recall: use shadow_read(\"{shadow_ref}\") or shadow_find(...) for full verbatim output]"
    );

    let mut body = String::new();
    if let Some(err_msg) = error {
        body.push_str(&format!("\nerror: {err_msg}"));
    }

    let diag_lines = extract_failure_diagnostic_lines(raw_content);
    if !diag_lines.is_empty() {
        body.push_str("\n--- diagnostic excerpt ---");
        for line in diag_lines {
            body.push('\n');
            body.push_str(&line);
        }
    } else {
        let fallback_budget = max_bytes.saturating_sub(header.len() + footer.len() + 32);
        body.push_str("\n--- head excerpt ---\n");
        body.push_str(&truncate_utf8_bytes(raw_content, fallback_budget));
    }

    let overhead = header.len().saturating_add(footer.len());
    if overhead >= max_bytes {
        return truncate_utf8_bytes(&format!("{header}{body}{footer}"), max_bytes);
    }

    let body_budget = max_bytes - overhead;
    let clipped_body = truncate_utf8_bytes(&body, body_budget);
    format!("{header}{clipped_body}{footer}")
}

fn build_normal_preview(
    tool_name: &str,
    raw_content: &str,
    shadow_ref: &str,
    head_bytes: usize,
    tail_bytes: usize,
    estimated_tokens: u64,
) -> String {
    let total_bytes = raw_content.len();
    let total_lines = raw_content.lines().count();
    let head = truncate_utf8_bytes(raw_content, head_bytes);
    let tail = tail_utf8_bytes(raw_content, tail_bytes);
    let omitted = total_bytes.saturating_sub(head.len().saturating_add(tail.len()));

    format!(
        "[INGRESS-OFFLOAD | tool={tool_name} | bytes={total_bytes} lines={total_lines} est_tokens={estimated_tokens} omitted_bytes={omitted}]\n\
         --- head ---\n\
         {head}\n\
         --- omitted {omitted} bytes (recall via shadow_read(\"{shadow_ref}\")) ---\n\
         --- tail ---\n\
         {tail}\n\
         [Shadow recall: {shadow_ref}]"
    )
}
