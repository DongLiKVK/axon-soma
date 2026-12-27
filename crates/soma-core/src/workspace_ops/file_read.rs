use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::SomaError;
use crate::text_match::extract_symbols;

use super::path_guard::{normalize_workspace_rel_for_policy, resolve_safe_path};
use super::truncation::floor_char_boundary;
use super::types::{
    DEFAULT_READ_FILE_MAX_LINES, MAX_READ_FILE_BATCH_INLINE_BUDGET, MAX_READ_FILE_BYTES,
    MAX_READ_FILE_LINES, READ_FILE_INLINE_BUDGET,
};

const MAX_READ_FILE_BATCH_PATHS: usize = 16;
const BATCH_HEADER_RESERVE_BYTES: usize = 512;

fn format_bounded_lines(
    lines: &[&str],
    start_1: usize,
    max_end_1: usize,
    body_cap: usize,
) -> (Vec<String>, usize, bool) {
    let mut body_lines = Vec::with_capacity(max_end_1.saturating_sub(start_1) + 1);
    let mut body_bytes = 0usize;
    let mut actual_end_1 = start_1.saturating_sub(1);
    let mut byte_capped = false;
    for line_no in start_1..=max_end_1 {
        let formatted = format!("L{line_no}: {}", lines[line_no - 1]);
        let added_bytes = formatted.len() + usize::from(!body_lines.is_empty());
        if body_bytes + added_bytes > body_cap {
            if body_lines.is_empty() {
                let cut = floor_char_boundary(&formatted, body_cap.max(128));
                body_lines.push(formatted[..cut].to_string());
                actual_end_1 = line_no;
            }
            byte_capped = true;
            break;
        }
        body_bytes += added_bytes;
        body_lines.push(formatted);
        actual_end_1 = line_no;
    }
    (body_lines, actual_end_1, byte_capped)
}

pub(super) fn exec_read_file(root: &Path, args: &Value) -> Result<String, SomaError> {
    if let Some(paths_val) = args.get("paths").filter(|v| !v.is_null()) {
        return exec_read_file_batch(root, paths_val, args);
    }
    let rel = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| {
            SomaError::InvalidRequest("read_file requires 'path' or non-empty 'paths'".to_string())
        })?;
    exec_read_single_file(root, &rel, args)
}

fn exec_read_file_batch(root: &Path, paths_val: &Value, args: &Value) -> Result<String, SomaError> {
    let arr = paths_val.as_array().ok_or_else(|| {
        SomaError::InvalidRequest("read_file 'paths' must be an array of strings".to_string())
    })?;
    if arr.is_empty() {
        return Err(SomaError::InvalidRequest(
            "read_file 'paths' must not be empty".to_string(),
        ));
    }
    if arr.len() > MAX_READ_FILE_BATCH_PATHS {
        return Err(SomaError::InvalidRequest(format!(
            "read_file 'paths' accepts at most {MAX_READ_FILE_BATCH_PATHS} paths, got {}",
            arr.len()
        )));
    }

    // Fail-closed security pre-pass: any out-of-workspace/escape path rejects the entire batch.
    let mut validated = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let raw = item
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SomaError::InvalidRequest(format!(
                    "read_file 'paths[{idx}]' must be a non-empty string"
                ))
            })?;
        let candidate = resolve_safe_path(root, raw, true)?;
        validated.push((raw.to_string(), candidate));
    }

    let start_arg = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).max(1));
    let end_arg = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    enum BatchEntry {
        Fixed(String),
        Loaded(String, String, usize, usize, usize, usize),
    }

    let mut entries = Vec::with_capacity(validated.len());
    for (raw, candidate) in validated {
        let display_rel = normalize_workspace_rel_for_policy(root, &raw);
        let err_sec = |msg: String| BatchEntry::Fixed(format!("=== {display_rel} ===\n[{msg}]"));
        if !candidate.exists() {
            entries.push(err_sec("error: path not found".to_string()));
            continue;
        }
        let target = resolve_safe_path(root, &raw, false)?;
        if !target.is_file() {
            entries.push(err_sec("error: path is a directory".to_string()));
            continue;
        }
        let text = match fs::read_to_string(&target) {
            Ok(t) => t,
            Err(err) => {
                entries.push(err_sec(format!("error: read failed: {err}")));
                continue;
            }
        };
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();
        if total_lines == 0 {
            entries.push(BatchEntry::Fixed(format!(
                "=== {display_rel} (empty file) ==="
            )));
            continue;
        }
        let start_1 = start_arg.unwrap_or(1);
        if start_1 > total_lines {
            entries.push(BatchEntry::Fixed(format!(
                "=== {display_rel} (lines {start_1}..={start_1} out of range; file has {total_lines} lines) ==="
            )));
            continue;
        }
        let max_end_1 = match end_arg {
            Some(end_1) if end_1 < start_1 => {
                entries.push(BatchEntry::Fixed(format!(
                    "=== {display_rel} (empty range of {total_lines} lines) ==="
                )));
                continue;
            }
            Some(end_1) => end_1
                .min(start_1.saturating_add(MAX_READ_FILE_LINES - 1))
                .min(total_lines),
            None => start_1
                .saturating_add(DEFAULT_READ_FILE_MAX_LINES - 1)
                .min(total_lines),
        };
        let mut est_body = 0usize;
        for (i, line) in lines[start_1 - 1..max_end_1].iter().enumerate() {
            let line_no = start_1 + i;
            let num_digits = line_no.checked_ilog10().unwrap_or(0) as usize + 1;
            est_body = est_body.saturating_add(num_digits + 3 + line.len() + usize::from(i > 0));
            if est_body >= MAX_READ_FILE_BYTES + 512 {
                break;
            }
        }
        let est_bytes = est_body.min(MAX_READ_FILE_BYTES) + display_rel.len() + 180;
        entries.push(BatchEntry::Loaded(
            display_rel,
            text,
            start_1,
            max_end_1,
            total_lines,
            est_bytes,
        ));
    }

    let k = entries.len();
    let batch_cap = if k >= 2 {
        READ_FILE_INLINE_BUDGET
            .saturating_mul(k)
            .min(MAX_READ_FILE_BATCH_INLINE_BUDGET)
            .saturating_sub(BATCH_HEADER_RESERVE_BYTES)
    } else {
        MAX_READ_FILE_BYTES + 512
    };
    let mut fixed_bytes = k.saturating_sub(1) * 2;
    let mut loaded_indices: Vec<(usize, usize)> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        match entry {
            BatchEntry::Fixed(s) => fixed_bytes = fixed_bytes.saturating_add(s.len()),
            BatchEntry::Loaded(_, _, _, _, _, est) => loaded_indices.push((idx, *est)),
        }
    }
    loaded_indices.sort_by_key(|&(idx, est)| (est, idx));
    let mut rem_budget = batch_cap.saturating_sub(fixed_bytes);
    let mut section_caps = vec![0usize; k];
    for (pos, &(idx, est)) in loaded_indices.iter().enumerate() {
        let fair = (rem_budget / (loaded_indices.len() - pos)).min(MAX_READ_FILE_BYTES + 256);
        let alloc = est.min(fair);
        section_caps[idx] = alloc;
        rem_budget = rem_budget.saturating_sub(alloc);
    }

    let mut sections = Vec::with_capacity(k);
    for (idx, entry) in entries.into_iter().enumerate() {
        match entry {
            BatchEntry::Fixed(s) => sections.push(s),
            BatchEntry::Loaded(display_rel, text, start_1, max_end_1, total_lines, est_bytes) => {
                let cap = section_caps[idx];
                let lines: Vec<&str> = text.lines().collect();
                let reserve = display_rel.len() * 2 + 128;
                let body_cap = if est_bytes <= cap {
                    MAX_READ_FILE_BYTES
                } else {
                    cap.saturating_sub(reserve).min(MAX_READ_FILE_BYTES)
                };
                let (body_lines, actual_end_1, byte_capped) =
                    format_bounded_lines(&lines, start_1, max_end_1, body_cap);
                let mut section = format!(
                    "=== {display_rel} (lines {start_1}..={actual_end_1} of {total_lines}) ==="
                );
                if !body_lines.is_empty() {
                    section.push('\n');
                    section.push_str(&body_lines.join("\n"));
                }
                if actual_end_1 < total_lines && (byte_capped || end_arg.is_none()) {
                    section.push_str(&format!(
                        "\n... [{} more lines; pass path=\"{display_rel}\" start_line={} to continue]",
                        total_lines - actual_end_1,
                        actual_end_1 + 1
                    ));
                }
                sections.push(section);
            }
        }
    }

    Ok(sections.join("\n\n"))
}

fn exec_read_single_file(root: &Path, rel: &str, args: &Value) -> Result<String, SomaError> {
    let target = resolve_safe_path(root, rel, false)?;
    let text = fs::read_to_string(&target)
        .map_err(|err| SomaError::Io(format!("read '{rel}' failed: {err}")))?;
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    if total_lines == 0 {
        return Ok(format!("// {rel} (empty file)"));
    }

    let mut start_arg = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).max(1));
    let mut end_arg = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    if let Some(sym_query) = args
        .get("symbol")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && (start_arg.is_none() || end_arg.is_none())
    {
        let symbols = extract_symbols(rel, &text);
        let exact: Vec<_> = symbols.iter().filter(|s| s.name == sym_query).collect();
        let matched = if !exact.is_empty() {
            exact
        } else {
            let needle = sym_query.to_ascii_lowercase();
            symbols
                .iter()
                .filter(|s| s.name.to_ascii_lowercase().contains(&needle))
                .collect()
        };
        match matched.len() {
            1 => {
                start_arg = Some(matched[0].start_line.max(1));
                end_arg = Some(matched[0].end_line.max(matched[0].start_line));
            }
            0 => {
                let sample: Vec<String> = symbols
                    .iter()
                    .take(20)
                    .map(|s| format!("{} (L{}..L{})", s.name, s.start_line, s.end_line))
                    .collect();
                let hint = if sample.is_empty() {
                    "no symbols indexed for this file".to_string()
                } else {
                    format!("available symbols: {}", sample.join(", "))
                };
                return Err(SomaError::InvalidRequest(format!(
                    "symbol '{sym_query}' not found in '{rel}'; {hint}"
                )));
            }
            count => {
                let list: Vec<String> = matched
                    .iter()
                    .take(20)
                    .map(|s| {
                        let owner = s
                            .container
                            .as_deref()
                            .map(|c| format!(" [{c}]"))
                            .unwrap_or_default();
                        format!(
                            "{} {}{owner} (L{}..L{})",
                            s.kind.as_str(),
                            s.name,
                            s.start_line,
                            s.end_line
                        )
                    })
                    .collect();
                return Err(SomaError::InvalidRequest(format!(
                    "symbol '{sym_query}' matched {count} entries in '{rel}'; pass start_line/end_line: {}",
                    list.join(", ")
                )));
            }
        }
    }

    let start_1 = start_arg.unwrap_or(1);
    let requested_end_1 = end_arg;

    if start_1 > total_lines {
        return Ok(format!(
            "// {rel} (lines {start_1}..={start_1} out of range; file has {total_lines} lines)"
        ));
    }

    let max_end_1 = match requested_end_1 {
        Some(end_1) if end_1 < start_1 => {
            return Ok(format!("// {rel} (empty range of {total_lines} lines)"));
        }
        Some(end_1) => end_1
            .min(start_1.saturating_add(MAX_READ_FILE_LINES - 1))
            .min(total_lines),
        None => start_1
            .saturating_add(DEFAULT_READ_FILE_MAX_LINES - 1)
            .min(total_lines),
    };

    let (body_lines, actual_end_1, byte_capped) =
        format_bounded_lines(&lines, start_1, max_end_1, MAX_READ_FILE_BYTES);

    let mut out = format!("// {rel} (lines {start_1}..={actual_end_1} of {total_lines})");
    if !body_lines.is_empty() {
        out.push('\n');
        out.push_str(&body_lines.join("\n"));
    }

    let truncated = actual_end_1 < total_lines
        && (byte_capped
            || requested_end_1.is_none()
            || requested_end_1.is_some_and(|req_end| req_end.min(total_lines) > actual_end_1));
    if truncated {
        let remaining = total_lines - actual_end_1;
        let next_start = actual_end_1 + 1;
        out.push_str(&format!(
            "\n... [{remaining} more lines; pass start_line={next_start} to continue]"
        ));
    } else if byte_capped {
        out.push_str("\n... [line truncated at 96 KiB]");
    }

    Ok(out)
}
