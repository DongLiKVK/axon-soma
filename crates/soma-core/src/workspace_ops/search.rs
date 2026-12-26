use std::cmp::Reverse;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::SomaError;
use crate::text_match::{SimpleRegex, score_search_match};

use super::path_guard::{path_explicitly_targets_soma, require_string_arg, resolve_safe_path};
use super::symbols::gather_target_files;
use super::truncation::floor_char_boundary;
use super::types::{
    BINARY_SNIFF_BYTES, DEFAULT_MAX_MATCHES_PER_FILE, DEFAULT_MAX_SEARCH_MATCHES,
    MAX_SEARCH_CANDIDATES, MAX_SEARCH_FILE_BYTES, MAX_SEARCH_MATCHES_LIMIT,
};

pub(super) fn read_searchable_text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_SEARCH_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
    if bytes[..sniff_len].contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

const MAX_SEARCH_LINE_PREVIEW_BYTES: usize = 240;

fn ceil_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn find_first_match_span(
    line: &str,
    query: &str,
    q_lower: Option<&str>,
    regex: Option<&SimpleRegex>,
) -> Option<(usize, usize)> {
    if let Some(re) = regex {
        re.find(line).map(|(s, e)| (s, e.saturating_sub(s).max(1)))
    } else if let Some(ql) = q_lower {
        line.to_ascii_lowercase()
            .find(ql)
            .map(|s| (s, ql.len().max(1)))
    } else {
        line.find(query).map(|s| (s, query.len().max(1)))
    }
}

fn format_search_line_window(line: &str, match_byte: usize, match_len: usize) -> String {
    if line.len() <= MAX_SEARCH_LINE_PREVIEW_BYTES {
        return line.to_string();
    }
    let clamped_match = match_byte.min(line.len());
    let match_end = clamped_match.saturating_add(match_len).min(line.len());
    if match_end <= MAX_SEARCH_LINE_PREVIEW_BYTES {
        let end = floor_char_boundary(line, MAX_SEARCH_LINE_PREVIEW_BYTES);
        return format!("{}... [clipped; match_byte={clamped_match}]", &line[..end]);
    }
    let half = MAX_SEARCH_LINE_PREVIEW_BYTES / 2;
    let mut start = ceil_char_boundary(line, clamped_match.saturating_sub(half));
    if start > clamped_match {
        start = floor_char_boundary(line, clamped_match);
    }
    let desired_end = start
        .saturating_add(MAX_SEARCH_LINE_PREVIEW_BYTES)
        .max(match_end)
        .min(line.len());
    let mut end = floor_char_boundary(line, desired_end);
    if end < match_end {
        end = ceil_char_boundary(line, match_end);
    }
    let prefix = if start > 0 { "..." } else { "" };
    let suffix = if end < line.len() { "..." } else { "" };
    format!(
        "{prefix}{}{suffix} [clipped; match_byte={clamped_match}]",
        &line[start..end]
    )
}

pub(super) fn exec_search_text(root: &Path, args: &Value) -> Result<String, SomaError> {
    let query = require_string_arg(args, "query")?;
    if query.is_empty() {
        return Err(SomaError::InvalidRequest(
            "search query must not be empty".to_string(),
        ));
    }
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let is_regex = args
        .get("is_regex")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let case_sensitive = args
        .get("case_sensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_glob = args
        .get("include_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let exclude_glob = args
        .get("exclude_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let respect_gitignore = args
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_matches = args
        .get("max_matches")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_SEARCH_MATCHES, |v| {
            (v as usize).clamp(1, MAX_SEARCH_MATCHES_LIMIT)
        });
    let max_matches_per_file = args
        .get("max_matches_per_file")
        .and_then(Value::as_u64)
        .map_or_else(
            || DEFAULT_MAX_MATCHES_PER_FILE.min(max_matches),
            |v| (v as usize).clamp(1, max_matches),
        );
    let prioritize_definitions = args
        .get("prioritize_definitions")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let regex = if is_regex {
        Some(
            SimpleRegex::compile(&query, !case_sensitive).map_err(|err| {
                SomaError::InvalidRequest(format!("invalid search regex '{query}': {err}"))
            })?,
        )
    } else {
        None
    };

    let include_soma = path_explicitly_targets_soma(rel, include_glob);
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let files = gather_target_files(
        &canon_root,
        &dir,
        respect_gitignore,
        include_glob,
        exclude_glob,
        include_soma,
    );

    let q_lower = (!is_regex && !case_sensitive).then(|| query.to_ascii_lowercase());
    let mut all_hits: Vec<(u8, String, usize, String)> = Vec::new();
    let mut total_matches_found = 0usize;
    let mut files_with_hits = 0usize;
    let mut truncated_per_file = false;
    let mut truncated_candidates = false;

    for rel_file in files {
        let full = canon_root.join(&rel_file);
        let Ok(canon_file) = fs::canonicalize(&full) else {
            continue;
        };
        if !canon_file.starts_with(&canon_root) {
            continue;
        }
        let Some(content) = read_searchable_text(&canon_file) else {
            continue;
        };
        let mut file_hits: Vec<(u8, usize, String)> = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if let Some((match_byte, match_len)) =
                find_first_match_span(line, &query, q_lower.as_deref(), regex.as_ref())
            {
                let score = if prioritize_definitions {
                    score_search_match(&rel_file, line, &query, regex.as_ref())
                } else {
                    1
                };
                let preview_line = format_search_line_window(line, match_byte, match_len);
                file_hits.push((score, idx + 1, preview_line));
            }
        }
        if file_hits.is_empty() {
            continue;
        }
        files_with_hits += 1;
        total_matches_found += file_hits.len();
        if file_hits.len() > max_matches_per_file {
            truncated_per_file = true;
            if prioritize_definitions {
                file_hits.sort_by_key(|(score, line_no, _)| (Reverse(*score), *line_no));
            }
            file_hits.truncate(max_matches_per_file);
        }
        for (score, line_no, line) in file_hits {
            if all_hits.len() < MAX_SEARCH_CANDIDATES {
                all_hits.push((score, rel_file.clone(), line_no, line));
            } else {
                truncated_candidates = true;
            }
        }
    }

    if all_hits.is_empty() {
        return Ok("(no matches)".to_string());
    }

    if prioritize_definitions {
        all_hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
    } else {
        all_hits.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
    }

    let truncated_global = all_hits.len() > max_matches;
    all_hits.truncate(max_matches);
    let shown = all_hits.len();

    let mut out = all_hits
        .into_iter()
        .map(|(_, rel_file, line_no, line)| format!("{rel_file}:{line_no}: {line}"))
        .collect::<Vec<_>>()
        .join("\n");

    if truncated_per_file || truncated_global || truncated_candidates {
        out.push_str(&format!(
            "\n... [truncated: showing {shown} of {total_matches_found} matches across {files_with_hits} files (max_matches={max_matches}, max_matches_per_file={max_matches_per_file})]"
        ));
    }

    Ok(out)
}
