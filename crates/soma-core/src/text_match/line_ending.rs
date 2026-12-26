//! Line-ending utilities, replacement types, and edited-context formatting.

use serde::{Deserialize, Serialize};

pub(super) const LINE_HINT_TOLERANCE: usize = 5;
pub(super) const CLOSEST_SNIPPET_CONTEXT_LINES: usize = 5;
pub(super) const MAX_CLOSEST_WINDOWS: usize = 5_000;
pub(super) const MAX_SNIPPET_LINE_CHARS: usize = 160;
pub(super) const MAX_REPORTED_MATCH_LOCATIONS: usize = 12;

/// Detected or requested newline convention for a text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEnding {
    Lf,
    CrLf,
}

/// A single atomic search-and-replace hunk within a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceHunk {
    pub old_str: String,
    pub new_str: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_occurrences: Option<usize>,
    #[serde(default)]
    pub replace_all: bool,
}

/// Outcome of validating and applying a batch of [`ReplaceHunk`] entries in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiReplaceResult {
    pub new_text: String,
    pub applied_replacements: usize,
    pub line_ending: LineEnding,
    pub normalized_indent_matches: usize,
    /// 1-based inclusive `(start_line, end_line)` spans in `new_text` for each applied edit.
    pub edited_ranges: Vec<(usize, usize)>,
}

/// Formats a compact line-numbered context preview around `edited_ranges` (capped at `max_bytes`).
#[must_use]
pub fn format_edited_context_preview(
    new_text: &str,
    edited_ranges: &[(usize, usize)],
    context_lines: usize,
    max_bytes: usize,
) -> String {
    if edited_ranges.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let lf = normalize_to_lf(new_text);
    let lines: Vec<&str> = if lf.is_empty() {
        Vec::new()
    } else {
        lf.lines().collect()
    };
    let total_lines = lines.len();
    if total_lines == 0 {
        return "(file is empty)".to_string();
    }

    let mut windows: Vec<(usize, usize)> = edited_ranges
        .iter()
        .map(|&(s, e)| {
            let lo = s
                .max(1)
                .saturating_sub(context_lines)
                .max(1)
                .min(total_lines);
            let hi = e
                .max(s)
                .saturating_add(context_lines)
                .min(total_lines)
                .max(lo);
            (lo, hi)
        })
        .collect();
    windows.sort_unstable();

    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(windows.len());
    for (lo, hi) in windows {
        if let Some(last) = merged.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }

    let mut parts = Vec::new();
    for (idx, &(lo, hi)) in merged.iter().enumerate() {
        if idx > 0 {
            parts.push("---".to_string());
        }
        for line_no in lo..=hi {
            parts.push(format!("L{line_no}: {}", lines[line_no - 1]));
        }
    }
    let rendered = parts.join("\n");
    if rendered.len() <= max_bytes {
        return rendered;
    }
    let min_start = edited_ranges
        .iter()
        .map(|&(s, _)| s.max(1))
        .min()
        .unwrap_or(1)
        .min(total_lines);
    let max_end = edited_ranges
        .iter()
        .map(|&(_, e)| e.max(1))
        .max()
        .unwrap_or(min_start)
        .min(total_lines)
        .max(min_start);
    let folded =
        format!("... [context folded; edited L{min_start}..=L{max_end} of {total_lines} lines]");
    if folded.len() <= max_bytes {
        folded
    } else {
        let mut end = max_bytes;
        while end > 0 && !folded.is_char_boundary(end) {
            end -= 1;
        }
        folded[..end].to_string()
    }
}

/// Detects whether `text` predominantly uses `\r\n` (CRLF) or `\n` (LF) line endings.
#[must_use]
pub fn detect_line_ending(text: &str) -> LineEnding {
    let bytes = text.as_bytes();
    let mut crlf = 0usize;
    let mut lf_only = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if idx > 0 && bytes[idx - 1] == b'\r' {
                crlf += 1;
            } else {
                lf_only += 1;
            }
        }
    }
    if crlf > 0 && crlf >= lf_only {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    }
}

/// Normalizes `\r\n` sequences to `\n`.
#[must_use]
pub fn normalize_to_lf(text: &str) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    }
}

/// Applies the requested [`LineEnding`] uniformly across `text`.
#[must_use]
pub fn apply_line_ending(text: &str, ending: LineEnding) -> String {
    let lf = normalize_to_lf(text);
    match ending {
        LineEnding::Lf => lf,
        LineEnding::CrLf => lf.replace('\n', "\r\n"),
    }
}

pub(super) fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

pub(super) fn byte_to_line_1(line_starts: &[usize], byte_offset: usize) -> usize {
    line_starts.partition_point(|&start| start <= byte_offset)
}

pub(super) fn truncate_snippet_line(line: &str) -> String {
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(MAX_SNIPPET_LINE_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

pub(super) fn format_line_window(lines: &[&str], start_1: usize, end_1: usize) -> String {
    if lines.is_empty() {
        return "(file is empty)".to_string();
    }
    let lo = start_1.max(1).min(lines.len());
    let hi = end_1.max(lo).min(lines.len());
    let mut out = Vec::with_capacity(hi - lo + 1);
    for line_no in lo..=hi {
        out.push(format!(
            "L{line_no}: {}",
            truncate_snippet_line(lines[line_no - 1])
        ));
    }
    out.join("\n")
}

pub(super) fn format_match_locations(
    matches: &[(usize, usize, usize, usize)],
    lines: &[&str],
) -> String {
    let shown = matches.len().min(MAX_REPORTED_MATCH_LOCATIONS);
    let mut parts = Vec::with_capacity(shown + 1);
    for &(_, _, start_line, end_line) in &matches[..shown] {
        let preview = lines
            .get(start_line.saturating_sub(1))
            .map(|l| truncate_snippet_line(l.trim()))
            .unwrap_or_default();
        if start_line == end_line {
            parts.push(format!("L{start_line}: {preview}"));
        } else {
            parts.push(format!("L{start_line}..L{end_line}: {preview}"));
        }
    }
    if matches.len() > shown {
        parts.push(format!("... ({} more matches)", matches.len() - shown));
    }
    parts.join("\n")
}
