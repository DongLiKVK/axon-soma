//! Atomic multi-hunk in-memory search-and-replace.

use std::fmt::Write as _;

use super::line_ending::{
    LINE_HINT_TOLERANCE, MultiReplaceResult, ReplaceHunk, apply_line_ending, byte_to_line_1,
    compute_line_starts, detect_line_ending, format_line_window, format_match_locations,
    normalize_to_lf,
};
use super::replace_match::{
    find_closest_snippet, find_normalized_indent_matches, find_trimmed_line_end_matches,
    reindent_replacement,
};

/// Validates and applies a batch of search-and-replace hunks atomically in memory.
///
/// Preserves the file's original line-ending convention (`\r\n` or `\n`).
/// Rejects the entire batch on any missing, ambiguous, count-mismatched, out-of-window,
/// or overlapping hunk, returning contextual line numbers and closest snippets to aid
/// single-turn recovery.
pub fn apply_multi_replace(
    path: &str,
    original_text: &str,
    hunks: &[ReplaceHunk],
) -> Result<MultiReplaceResult, String> {
    match apply_multi_replace_simultaneous(path, original_text, hunks) {
        Ok(res) => Ok(res),
        Err(orig_err) if hunks.len() >= 2 => {
            super::sequential_fallback::try_apply_hunks_sequentially(path, original_text, hunks)
                .ok_or(orig_err)
        }
        Err(orig_err) => Err(orig_err),
    }
}

pub(super) fn apply_multi_replace_simultaneous(
    path: &str,
    original_text: &str,
    hunks: &[ReplaceHunk],
) -> Result<MultiReplaceResult, String> {
    if hunks.is_empty() {
        return Err("replacement batch must not be empty".to_string());
    }

    let line_ending = detect_line_ending(original_text);
    let lf_text = normalize_to_lf(original_text);
    let line_starts = compute_line_starts(&lf_text);
    let lf_lines: Vec<&str> = if lf_text.is_empty() {
        Vec::new()
    } else {
        lf_text.split('\n').collect()
    };

    let mut resolved_spans: Vec<(usize, usize, String, usize)> = Vec::new();
    let mut normalized_indent_matches = 0usize;

    for (idx, hunk) in hunks.iter().enumerate() {
        if hunk.old_str.is_empty() {
            return Err(format!("hunk[{idx}]: 'old_str' must not be empty"));
        }
        if hunk.expected_occurrences == Some(0) {
            return Err(format!("hunk[{idx}]: 'expected_occurrences' must be >= 1"));
        }
        if hunk.start_line == Some(0) {
            return Err(format!("hunk[{idx}]: 'start_line' must be >= 1"));
        }
        if hunk.end_line == Some(0) {
            return Err(format!("hunk[{idx}]: 'end_line' must be >= 1"));
        }
        if let (Some(s), Some(e)) = (hunk.start_line, hunk.end_line)
            && e < s
        {
            return Err(format!(
                "hunk[{idx}]: 'end_line' ({e}) must be >= 'start_line' ({s})"
            ));
        }

        let lf_old_raw = normalize_to_lf(&hunk.old_str);
        let lf_new_raw = normalize_to_lf(&hunk.new_str);
        let (lf_old, lf_new) = super::sequential_fallback::strip_accidental_read_line_prefixes(
            &lf_text,
            &lf_old_raw,
            &lf_new_raw,
        );
        let allow_normalized_fallback =
            !hunk.replace_all && hunk.expected_occurrences.is_none_or(|n| n == 1);

        let all_matches: Vec<(usize, usize, usize, usize)> = lf_text
            .match_indices(&lf_old)
            .map(|(start_byte, _)| {
                let end_byte = start_byte + lf_old.len();
                let start_line = byte_to_line_1(&line_starts, start_byte);
                let end_line =
                    byte_to_line_1(&line_starts, end_byte.saturating_sub(1).max(start_byte));
                (start_byte, end_byte, start_line, end_line)
            })
            .collect();

        let try_normalized = |s_opt: Option<usize>,
                              e_opt: Option<usize>|
         -> Result<Option<(usize, usize, String)>, String> {
            if !allow_normalized_fallback {
                return Ok(None);
            }
            let trimmed = find_trimmed_line_end_matches(
                &lf_text,
                &lf_lines,
                &line_starts,
                &lf_old,
                s_opt,
                e_opt,
            );
            if trimmed.len() == 1 {
                return Ok(Some((trimmed[0].0, trimmed[0].1, lf_new.clone())));
            }
            if trimmed.len() > 1 {
                return Err(format!(
                    "hunk[{idx}]: 'old_str' matched {} times after whitespace/indent normalization in '{path}'; provide more context or start_line/end_line:\n{}",
                    trimmed.len(),
                    format_match_locations(&trimmed, &lf_lines)
                ));
            }
            let cands = find_normalized_indent_matches(
                &lf_text,
                &lf_lines,
                &line_starts,
                &lf_old,
                s_opt,
                e_opt,
            );
            match cands.len() {
                0 => Ok(None),
                1 => {
                    let c = &cands[0];
                    let reindented = reindent_replacement(&lf_new, &c.old_common, &c.file_common);
                    Ok(Some((c.start_byte, c.end_byte, reindented)))
                }
                n => {
                    let locs: Vec<(usize, usize, usize, usize)> = cands
                        .iter()
                        .map(|c| (c.start_byte, c.end_byte, c.start_line, c.end_line))
                        .collect();
                    Err(format!(
                        "hunk[{idx}]: 'old_str' matched {n} times after whitespace/indent normalization in '{path}'; provide more context or start_line/end_line:\n{}",
                        format_match_locations(&locs, &lf_lines)
                    ))
                }
            }
        };

        let selected: Vec<(usize, usize, usize, usize)> = match (hunk.start_line, hunk.end_line) {
            (Some(s), Some(e)) => {
                let in_win: Vec<_> = all_matches
                    .iter()
                    .copied()
                    .filter(|&(_, _, ml_start, ml_end)| ml_start >= s && ml_end <= e)
                    .collect();
                if in_win.is_empty() {
                    if let Some((sb, eb, rep)) = try_normalized(Some(s), Some(e))? {
                        normalized_indent_matches += 1;
                        resolved_spans.push((sb, eb, rep, idx));
                        continue;
                    }
                    match super::sequential_fallback::find_expanded_window_unique_match(
                        &all_matches,
                        s,
                        e,
                        allow_normalized_fallback,
                        try_normalized,
                    )? {
                        super::sequential_fallback::ExpandedWindowMatch::Normalized((
                            sb,
                            eb,
                            rep,
                        )) => {
                            normalized_indent_matches += 1;
                            resolved_spans.push((sb, eb, rep, idx));
                            continue;
                        }
                        super::sequential_fallback::ExpandedWindowMatch::Exact(exact) => exact,
                        super::sequential_fallback::ExpandedWindowMatch::None => {
                            let window = format_line_window(&lf_lines, s, e);
                            let mut msg = format!(
                                "hunk[{idx}]: 'old_str' not found in lines L{s}..=L{e} of '{path}'."
                            );
                            if !all_matches.is_empty() {
                                let _ = write!(
                                    msg,
                                    "\nFound {} occurrence(s) outside window:\n{}",
                                    all_matches.len(),
                                    format_match_locations(&all_matches, &lf_lines)
                                );
                            }
                            let _ = write!(msg, "\nLines L{s}..=L{e}:\n{window}");
                            if all_matches.is_empty() {
                                let closest = find_closest_snippet(&lf_lines, &lf_old, Some(s));
                                let _ = write!(msg, "\n{}", closest.format_hint());
                            }
                            return Err(msg);
                        }
                    }
                } else {
                    in_win
                }
            }
            (Some(s), None) => {
                let multi_mode = hunk.expected_occurrences.is_some_and(|n| n > 1)
                    || (hunk.expected_occurrences.is_none() && hunk.replace_all);
                if multi_mode {
                    let from_line: Vec<_> = all_matches
                        .iter()
                        .copied()
                        .filter(|&(_, _, ml_start, _)| ml_start >= s)
                        .collect();
                    if from_line.is_empty() {
                        let closest = find_closest_snippet(&lf_lines, &lf_old, Some(s));
                        let mut msg = format!(
                            "hunk[{idx}]: 'old_str' not found at or after line L{s} in '{path}'."
                        );
                        if !all_matches.is_empty() {
                            let _ = write!(
                                msg,
                                "\nFound {} occurrence(s) earlier in file:\n{}",
                                all_matches.len(),
                                format_match_locations(&all_matches, &lf_lines)
                            );
                        }
                        let _ = write!(msg, "\n{}", closest.format_hint());
                        return Err(msg);
                    }
                    from_line
                } else {
                    let near: Vec<_> = all_matches
                        .iter()
                        .copied()
                        .filter(|&(_, _, ml_start, _)| ml_start.abs_diff(s) <= LINE_HINT_TOLERANCE)
                        .collect();
                    if near.is_empty() {
                        if let Some((sb, eb, rep)) = try_normalized(Some(s), None)? {
                            normalized_indent_matches += 1;
                            resolved_spans.push((sb, eb, rep, idx));
                            continue;
                        }
                        if allow_normalized_fallback && all_matches.len() == 1 {
                            all_matches.clone()
                        } else {
                            let closest = find_closest_snippet(&lf_lines, &lf_old, Some(s));
                            let mut msg = format!(
                                "hunk[{idx}]: 'old_str' not found near line L{s} (+/-{LINE_HINT_TOLERANCE}) in '{path}'."
                            );
                            if !all_matches.is_empty() {
                                let _ = write!(
                                    msg,
                                    "\nFound {} occurrence(s) elsewhere:\n{}",
                                    all_matches.len(),
                                    format_match_locations(&all_matches, &lf_lines)
                                );
                            }
                            let _ = write!(msg, "\n{}", closest.format_hint());
                            return Err(msg);
                        }
                    } else if near.len() > 1 {
                        let exact: Vec<_> = near
                            .iter()
                            .copied()
                            .filter(|&(_, _, ml_start, _)| ml_start == s)
                            .collect();
                        if exact.len() == 1 { exact } else { near }
                    } else {
                        near
                    }
                }
            }
            (None, Some(e)) => {
                let before: Vec<_> = all_matches
                    .iter()
                    .copied()
                    .filter(|&(_, _, _, ml_end)| ml_end <= e)
                    .collect();
                if before.is_empty() {
                    if let Some((sb, eb, rep)) = try_normalized(None, Some(e))? {
                        normalized_indent_matches += 1;
                        resolved_spans.push((sb, eb, rep, idx));
                        continue;
                    }
                    let closest = find_closest_snippet(&lf_lines, &lf_old, Some(e));
                    let mut msg = format!(
                        "hunk[{idx}]: 'old_str' not found at or before line L{e} in '{path}'."
                    );
                    if !all_matches.is_empty() {
                        let _ = write!(
                            msg,
                            "\nFound {} occurrence(s) after line L{e}:\n{}",
                            all_matches.len(),
                            format_match_locations(&all_matches, &lf_lines)
                        );
                    }
                    let _ = write!(msg, "\n{}", closest.format_hint());
                    return Err(msg);
                }
                before
            }
            (None, None) => {
                if all_matches.is_empty()
                    && let Some((sb, eb, rep)) = try_normalized(None, None)?
                {
                    normalized_indent_matches += 1;
                    resolved_spans.push((sb, eb, rep, idx));
                    continue;
                }
                all_matches
            }
        };

        if let Some(expected) = hunk.expected_occurrences {
            if selected.len() != expected {
                if selected.is_empty() {
                    let closest = find_closest_snippet(&lf_lines, &lf_old, hunk.start_line);
                    return Err(format!(
                        "hunk[{idx}]: 'old_str' not found in '{path}' (expected {expected} occurrence(s)).\n{}",
                        closest.format_hint()
                    ));
                }
                return Err(format!(
                    "hunk[{idx}]: expected {expected} occurrence(s) of 'old_str' in '{path}', found {}:\n{}",
                    selected.len(),
                    format_match_locations(&selected, &lf_lines)
                ));
            }
        } else if selected.is_empty() {
            let closest = find_closest_snippet(&lf_lines, &lf_old, hunk.start_line);
            return Err(format!(
                "hunk[{idx}]: 'old_str' not found in '{path}'.\n{}",
                closest.format_hint()
            ));
        } else if !hunk.replace_all && selected.len() > 1 {
            return Err(format!(
                "hunk[{idx}]: 'old_str' matched {} times in '{path}'; provide more context, start_line/end_line, or expected_occurrences:\n{}",
                selected.len(),
                format_match_locations(&selected, &lf_lines)
            ));
        }

        for (start_byte, end_byte, _, _) in selected {
            resolved_spans.push((start_byte, end_byte, lf_new.clone(), idx));
        }
    }

    resolved_spans.sort_by_key(|(start, end, _, _)| (*start, *end));
    for pair in resolved_spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            let l0_start = byte_to_line_1(&line_starts, pair[0].0);
            let l0_end = byte_to_line_1(&line_starts, pair[0].1.saturating_sub(1).max(pair[0].0));
            let l1_start = byte_to_line_1(&line_starts, pair[1].0);
            let l1_end = byte_to_line_1(&line_starts, pair[1].1.saturating_sub(1).max(pair[1].0));
            return Err(format!(
                "overlapping edit ranges in '{path}': hunk[{}] (L{l0_start}..=L{l0_end}, bytes {}..{}) overlaps hunk[{}] (L{l1_start}..=L{l1_end}, bytes {}..{})",
                pair[0].3, pair[0].0, pair[0].1, pair[1].3, pair[1].0, pair[1].1
            ));
        }
    }

    let mut updated_lf = lf_text;
    let mut edited_ranges: Vec<(usize, usize)> = Vec::with_capacity(resolved_spans.len());
    let mut byte_delta: isize = 0;
    for (start, end, replacement, _) in &resolved_spans {
        let new_start = (*start as isize + byte_delta).max(0) as usize;
        byte_delta += replacement.len() as isize - (*end - *start) as isize;
        edited_ranges.push((new_start, new_start + replacement.len()));
    }
    for (start, end, replacement, _) in resolved_spans.iter().rev() {
        updated_lf.replace_range(*start..*end, replacement);
    }
    let updated_line_starts = compute_line_starts(&updated_lf);
    let edited_line_ranges: Vec<(usize, usize)> = edited_ranges
        .into_iter()
        .map(|(new_start, new_end)| {
            let s_line = byte_to_line_1(&updated_line_starts, new_start.min(updated_lf.len()));
            let end_probe = if new_end > new_start {
                new_end - 1
            } else {
                new_start
            }
            .min(updated_lf.len());
            let e_line = byte_to_line_1(&updated_line_starts, end_probe).max(s_line);
            (s_line, e_line)
        })
        .collect();

    let new_text = apply_line_ending(&updated_lf, line_ending);
    Ok(MultiReplaceResult {
        new_text,
        applied_replacements: resolved_spans.len(),
        line_ending,
        normalized_indent_matches,
        edited_ranges: edited_line_ranges,
    })
}
