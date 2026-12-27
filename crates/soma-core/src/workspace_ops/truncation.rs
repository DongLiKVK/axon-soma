use std::time::Instant;

use super::types::{
    COMMAND_SEARCH_INLINE_BUDGET, DEFAULT_CMD_TIMEOUT_MS, DEFAULT_TOOL_INLINE_BUDGET,
    MAX_CMD_TIMEOUT_MS, MAX_READ_FILE_BATCH_INLINE_BUDGET, MIN_CMD_TIMEOUT_MS,
    READ_FILE_INLINE_BUDGET, TURN_DEADLINE_MIN_CLAMP_MS, TURN_DEADLINE_SAFETY_BUFFER_MS,
};

/// Returns the tiered inline byte budget for `tool_name`.
#[must_use]
pub fn inline_budget_for_tool(tool_name: &str) -> usize {
    match tool_name {
        "read_file" => READ_FILE_INLINE_BUDGET,
        "run_command" | "search_text" | "glob_files" => COMMAND_SEARCH_INLINE_BUDGET,
        _ => DEFAULT_TOOL_INLINE_BUDGET,
    }
}

/// Returns the effective inline byte budget for a concrete tool call.
/// Multi-file `read_file(paths=[...])` batches scale linearly by file count up to
/// `MAX_READ_FILE_BATCH_INLINE_BUDGET` (160 KiB) so trailing files are never starved.
#[must_use]
pub fn inline_budget_for_call(call: &axon_protocol::ToolCallRequest) -> usize {
    if call.tool_name == "read_file"
        && let Some(arr) = call
            .arguments
            .get("paths")
            .and_then(serde_json::Value::as_array)
        && !arr.is_empty()
    {
        let k = arr.len().clamp(1, 16);
        if k >= 2 {
            return READ_FILE_INLINE_BUDGET
                .saturating_mul(k)
                .min(MAX_READ_FILE_BATCH_INLINE_BUDGET);
        }
    }
    inline_budget_for_tool(&call.tool_name)
}

/// Truncates `text` strictly on a `\n` line boundary (unless line 1 alone exceeds `max_bytes`),
/// appending a compact offload reference within `max_bytes`.
#[must_use]
pub fn truncate_on_line_boundary(text: &str, max_bytes: usize, handle_id: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = format!(
        "\n... [truncated at line boundary; full output ({} bytes) in {handle_id}]",
        text.len()
    );
    if max_bytes <= marker.len() {
        let end = floor_char_boundary(text, max_bytes);
        return text[..end].to_string();
    }
    let avail = max_bytes - marker.len();
    let candidate_end = floor_char_boundary(text, avail);
    let prefix = &text[..candidate_end];
    // First line alone exceeded `avail`: fall back to UTF-8 char boundary.
    let cut = prefix.rfind('\n').unwrap_or(candidate_end);
    let mut out = String::with_capacity(cut + marker.len());
    out.push_str(&text[..cut]);
    out.push_str(&marker);
    out
}

/// Head + Tail truncation retaining ~35% head and ~65% tail (preserving compiler/test errors at tail).
#[must_use]
pub fn truncate_head_tail(text: &str, max_bytes: usize, handle_id: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let total_bytes = text.len();
    let total_lines = text.lines().count();
    let marker_template = |lines: usize, bytes: usize| {
        format!("\n... [omitted {lines} lines / {bytes} bytes; full output in {handle_id}] ...\n")
    };
    let worst_marker = marker_template(total_lines, total_bytes);
    if max_bytes <= worst_marker.len() + 32 {
        return truncate_on_line_boundary(text, max_bytes, handle_id);
    }
    let content_budget = max_bytes - worst_marker.len();
    let head_target = (content_budget * 35) / 100;
    let tail_target = content_budget - head_target;

    let head_raw_end = floor_char_boundary(text, head_target);
    let head_end = text[..head_raw_end]
        .rfind('\n')
        .filter(|&pos| pos > 0)
        .unwrap_or(head_raw_end);

    let mut tail_raw_start = text.len().saturating_sub(tail_target);
    while tail_raw_start < text.len() && !text.is_char_boundary(tail_raw_start) {
        tail_raw_start += 1;
    }
    let tail_start = text[tail_raw_start..]
        .find('\n')
        .map(|off| tail_raw_start + off + 1)
        .filter(|&pos| pos < text.len() && pos >= head_end)
        .unwrap_or_else(|| tail_raw_start.max(head_end));

    let omitted = &text[head_end..tail_start];
    let omitted_bytes = omitted.len();
    let omitted_lines = omitted.lines().count();
    let marker = marker_template(omitted_lines, omitted_bytes);
    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    if out.len() > max_bytes {
        return truncate_on_line_boundary(text, max_bytes, handle_id);
    }
    out
}

/// Computes effective `run_command` timeout in ms, optionally clamped by the enclosing turn deadline.
#[must_use]
pub fn effective_command_timeout_ms(
    requested_ms: Option<u64>,
    turn_deadline: Option<Instant>,
    now: Instant,
) -> u64 {
    let base = requested_ms
        .unwrap_or(DEFAULT_CMD_TIMEOUT_MS)
        .clamp(MIN_CMD_TIMEOUT_MS, MAX_CMD_TIMEOUT_MS);
    match turn_deadline {
        Some(deadline) => {
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            let budget_cap = remaining_ms
                .saturating_sub(TURN_DEADLINE_SAFETY_BUFFER_MS)
                .max(TURN_DEADLINE_MIN_CLAMP_MS);
            base.min(budget_cap)
        }
        None => base,
    }
}

pub(super) fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}
