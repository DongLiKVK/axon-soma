//! Edit-matching tolerance helpers: `L{n}: ` prefix stripping, ±8 local window
//! uniqueness fallback, and sequential atomic multi-hunk replay.

use super::line_ending::{
    MultiReplaceResult, ReplaceHunk, byte_to_line_1, compute_line_starts, detect_line_ending,
};
use super::multi_replace::apply_multi_replace_simultaneous;

const EXPANDED_WINDOW_TOLERANCE: usize = 8;

fn strip_single_line_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('L')?;
    let digit_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_end == 0 {
        return None;
    }
    let after_digits = &rest[digit_end..];
    if let Some(after_colon_space) = after_digits.strip_prefix(": ") {
        Some(after_colon_space)
    } else {
        after_digits.strip_prefix(':')
    }
}

fn try_strip_block_prefixes(block: &str) -> Option<String> {
    let had_trailing_nl = block.ends_with('\n');
    let body = if had_trailing_nl {
        &block[..block.len() - 1]
    } else {
        block
    };
    let mut matched_any = false;
    let mut out_lines = Vec::new();
    for line in body.split('\n') {
        if line.trim().is_empty() {
            out_lines.push("");
        } else {
            let stripped = strip_single_line_prefix(line)?;
            matched_any = true;
            out_lines.push(stripped);
        }
    }
    if !matched_any {
        return None;
    }
    let mut joined = out_lines.join("\n");
    if joined.is_empty() {
        return None;
    }
    if had_trailing_nl {
        joined.push('\n');
    }
    Some(joined)
}

/// When `lf_old` has 0 exact matches in `lf_text` and every non-empty line in
/// `lf_old` carries a `read_file`-style `L{line_no}: ` prefix, strips those
/// prefixes automatically (and strips `lf_new` only if every non-empty line in
/// `lf_new` also carries that prefix).
pub(super) fn strip_accidental_read_line_prefixes(
    lf_text: &str,
    lf_old: &str,
    lf_new: &str,
) -> (String, String) {
    if lf_text.contains(lf_old) {
        return (lf_old.to_string(), lf_new.to_string());
    }
    let Some(clean_old) = try_strip_block_prefixes(lf_old) else {
        return (lf_old.to_string(), lf_new.to_string());
    };
    let clean_new = try_strip_block_prefixes(lf_new).unwrap_or_else(|| lf_new.to_string());
    (clean_old, clean_new)
}

pub(super) enum ExpandedWindowMatch {
    Exact(Vec<(usize, usize, usize, usize)>),
    Normalized((usize, usize, String)),
    None,
}

/// Checks an expanded `[s-8, e+8]` window for a locally unique exact match (or
/// caller-provided normalized fallback) when the strict `[s, e]` window missed.
pub(super) fn find_expanded_window_unique_match<F>(
    all_matches: &[(usize, usize, usize, usize)],
    s: usize,
    e: usize,
    allow_normalized_fallback: bool,
    mut try_normalized: F,
) -> Result<ExpandedWindowMatch, String>
where
    F: FnMut(Option<usize>, Option<usize>) -> Result<Option<(usize, usize, String)>, String>,
{
    if !allow_normalized_fallback {
        return Ok(ExpandedWindowMatch::None);
    }
    let ext_s = s.saturating_sub(EXPANDED_WINDOW_TOLERANCE).max(1);
    let ext_e = e.saturating_add(EXPANDED_WINDOW_TOLERANCE);
    let in_ext: Vec<_> = all_matches
        .iter()
        .copied()
        .filter(|&(_, _, ml_start, ml_end)| ml_start >= ext_s && ml_end <= ext_e)
        .collect();
    if in_ext.len() == 1 {
        return Ok(ExpandedWindowMatch::Exact(in_ext));
    }
    if in_ext.is_empty()
        && let Some(norm) = try_normalized(Some(ext_s), Some(ext_e))?
    {
        return Ok(ExpandedWindowMatch::Normalized(norm));
    }
    if all_matches.len() == 1
        && (all_matches[0].2.abs_diff(s) <= 25 || all_matches[0].3.abs_diff(e) <= 25)
    {
        return Ok(ExpandedWindowMatch::Exact(all_matches.to_vec()));
    }
    Ok(ExpandedWindowMatch::None)
}

/// Sequential in-memory fallback when simultaneous multi-hunk matching fails
/// (e.g., adjacent hunks share 1 boundary context line or `hunk[1]` depends on
/// text introduced by `hunk[0]`). Rejects and returns `None` on any error or
/// ambiguity so no partial result is ever produced.
pub(super) fn try_apply_hunks_sequentially(
    path: &str,
    original_text: &str,
    hunks: &[ReplaceHunk],
) -> Option<MultiReplaceResult> {
    if hunks.len() < 2 {
        return None;
    }
    let line_ending = detect_line_ending(original_text);
    let mut current_text = original_text.to_string();
    let mut total_replacements = 0usize;
    let mut total_normalized = 0usize;
    let mut collected_ranges: Vec<(usize, usize)> = Vec::new();

    for hunk in hunks {
        let step =
            apply_multi_replace_simultaneous(path, &current_text, std::slice::from_ref(hunk))
                .ok()?;
        current_text = step.new_text;
        total_replacements += step.applied_replacements;
        total_normalized += step.normalized_indent_matches;
        collected_ranges.extend(step.edited_ranges);
    }

    let final_lf = super::line_ending::normalize_to_lf(&current_text);
    let final_line_starts = compute_line_starts(&final_lf);
    let final_line_count = byte_to_line_1(&final_line_starts, final_lf.len()).max(1);
    let edited_ranges: Vec<(usize, usize)> = collected_ranges
        .into_iter()
        .map(|(s, e)| {
            let cs = s.clamp(1, final_line_count);
            let ce = e.clamp(cs, final_line_count);
            (cs, ce)
        })
        .collect();

    Some(MultiReplaceResult {
        new_text: current_text,
        applied_replacements: total_replacements,
        line_ending,
        normalized_indent_matches: total_normalized,
        edited_ranges,
    })
}
