//! Fuzzy closest-snippet ranking and indentation-normalized hunk matching.

use std::collections::HashSet;

use super::line_ending::{
    CLOSEST_SNIPPET_CONTEXT_LINES, LINE_HINT_TOLERANCE, MAX_CLOSEST_WINDOWS, format_line_window,
};

fn tokenize_words(s: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

fn char_bigrams(s: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = s
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .take(512)
        .collect();
    let mut out = HashSet::new();
    for pair in chars.windows(2) {
        out.insert((pair[0], pair[1]));
    }
    out
}

fn jaccard_score<T: Eq + std::hash::Hash>(a: &HashSet<T>, b: &HashSet<T>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.len() + b.len() - a.intersection(b).count();
    if union == 0 {
        0.0
    } else {
        inter / (union as f64)
    }
}

pub(super) struct ClosestSnippet {
    best_start_1: usize,
    best_end_1: usize,
    ctx_start_1: usize,
    ctx_end_1: usize,
    snippet: String,
}

impl ClosestSnippet {
    pub(super) fn format_hint(&self) -> String {
        format!(
            "Closest match hint: L{}..=L{} (showing ±{CLOSEST_SNIPPET_CONTEXT_LINES} lines L{}..=L{}; retry with start_line={}, end_line={}):\n{}",
            self.best_start_1,
            self.best_end_1,
            self.ctx_start_1,
            self.ctx_end_1,
            self.best_start_1,
            self.best_end_1,
            self.snippet
        )
    }
}

pub(super) fn find_closest_snippet(
    lines: &[&str],
    target: &str,
    line_hint: Option<usize>,
) -> ClosestSnippet {
    if lines.is_empty() {
        return ClosestSnippet {
            best_start_1: 1,
            best_end_1: 1,
            ctx_start_1: 1,
            ctx_end_1: 1,
            snippet: "(file is empty)".to_string(),
        };
    }

    let target_line_count = target.lines().count().clamp(1, 12);
    let win_size = target_line_count.min(lines.len());
    let max_start = lines.len() - win_size;
    let target_tokens = tokenize_words(target);
    let target_bigrams = char_bigrams(target);

    let (scan_lo, scan_hi) = if max_start < MAX_CLOSEST_WINDOWS {
        (0, max_start)
    } else if let Some(hint) = line_hint {
        let center = hint.saturating_sub(1).min(max_start);
        let half = MAX_CLOSEST_WINDOWS / 2;
        let lo = center.saturating_sub(half);
        let hi = (lo + MAX_CLOSEST_WINDOWS - 1).min(max_start);
        (lo, hi)
    } else {
        (0, MAX_CLOSEST_WINDOWS - 1)
    };

    let mut best_start = scan_lo;
    let mut best_score = -1.0f64;

    for start in scan_lo..=scan_hi {
        let window_text = lines[start..start + win_size].join("\n");
        let win_tokens = tokenize_words(&window_text);
        let win_bigrams = char_bigrams(&window_text);
        let tok_sim = jaccard_score(&target_tokens, &win_tokens);
        let bg_sim = jaccard_score(&target_bigrams, &win_bigrams);
        let prox_bonus = if let Some(hint) = line_hint {
            let dist = (start + 1).abs_diff(hint) as f64;
            0.08 / (1.0 + dist * 0.1)
        } else {
            0.0
        };
        let score = 0.55 * tok_sim + 0.45 * bg_sim + prox_bonus;
        if score > best_score {
            best_score = score;
            best_start = start;
        }
    }

    let best_start_1 = best_start + 1;
    let best_end_1 = (best_start + win_size).min(lines.len());
    let ctx_start_1 = best_start_1
        .saturating_sub(CLOSEST_SNIPPET_CONTEXT_LINES)
        .max(1);
    let ctx_end_1 = (best_end_1 + CLOSEST_SNIPPET_CONTEXT_LINES).min(lines.len());
    ClosestSnippet {
        best_start_1,
        best_end_1,
        ctx_start_1,
        ctx_end_1,
        snippet: format_line_window(lines, ctx_start_1, ctx_end_1),
    }
}

pub(super) fn split_leading_ws(line: &str) -> (&str, &str) {
    let split = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    (&line[..split], &line[split..])
}

pub(super) fn trim_trailing_horiz_ws(line: &str) -> &str {
    line.trim_end()
}

pub(super) fn find_trimmed_line_end_matches(
    lf_text: &str,
    lf_lines: &[&str],
    line_starts: &[usize],
    lf_old: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Vec<(usize, usize, usize, usize)> {
    let had_trailing_nl = lf_old.ends_with('\n');
    let old_body = if had_trailing_nl {
        &lf_old[..lf_old.len() - 1]
    } else {
        lf_old
    };
    let old_lines: Vec<&str> = old_body.split('\n').map(trim_trailing_horiz_ws).collect();
    if old_lines.is_empty() || old_lines.len() > lf_lines.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for i in 0..=(lf_lines.len() - old_lines.len()) {
        let s1 = i + 1;
        let e1 = i + old_lines.len();
        let in_scope = match (start_line, end_line) {
            (Some(s), Some(e)) => s1 >= s && e1 <= e,
            (Some(s), None) => s1.abs_diff(s) <= LINE_HINT_TOLERANCE,
            (None, Some(e)) => e1 <= e,
            (None, None) => true,
        };
        if !in_scope
            || (0..old_lines.len()).any(|k| trim_trailing_horiz_ws(lf_lines[i + k]) != old_lines[k])
        {
            continue;
        }
        let sb = line_starts[i];
        let last = i + old_lines.len() - 1;
        let mut eb = line_starts[last] + lf_lines[last].len();
        if had_trailing_nl && eb < lf_text.len() && lf_text.as_bytes()[eb] == b'\n' {
            eb += 1;
        }
        matches.push((sb, eb, s1, e1));
    }
    matches
}

pub(super) fn longest_common_ws_prefix<'a>(indents: &[&'a str]) -> &'a str {
    let Some(first) = indents.first() else {
        return "";
    };
    let mut prefix_len = first.len();
    for ind in &indents[1..] {
        let mut common = 0usize;
        let max_len = prefix_len.min(ind.len());
        let fb = first.as_bytes();
        let ib = ind.as_bytes();
        while common < max_len && fb[common] == ib[common] {
            common += 1;
        }
        prefix_len = common;
    }
    &first[..prefix_len]
}

pub(super) fn reindent_replacement(lf_new: &str, old_common: &str, file_common: &str) -> String {
    if old_common == file_common {
        return lf_new.to_string();
    }
    let had_trailing_nl = lf_new.ends_with('\n');
    let body = if had_trailing_nl {
        &lf_new[..lf_new.len() - 1]
    } else {
        lf_new
    };
    if body.is_empty() {
        return lf_new.to_string();
    }

    let mut out_lines = Vec::new();
    for line in body.split('\n') {
        if trim_trailing_horiz_ws(line).is_empty() {
            out_lines.push(String::new());
            continue;
        }
        let stripped = if let Some(rest) = line.strip_prefix(old_common) {
            rest
        } else {
            let common = longest_common_ws_prefix(&[line, old_common]).len();
            &line[common..]
        };
        out_lines.push(format!("{file_common}{stripped}"));
    }

    let mut joined = out_lines.join("\n");
    if had_trailing_nl {
        joined.push('\n');
    }
    joined
}

pub(super) struct NormalizedCandidate {
    pub(super) start_byte: usize,
    pub(super) end_byte: usize,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    pub(super) old_common: String,
    pub(super) file_common: String,
}

pub(super) fn find_normalized_indent_matches(
    lf_text: &str,
    lf_lines: &[&str],
    line_starts: &[usize],
    lf_old: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Vec<NormalizedCandidate> {
    if !lf_old.chars().any(|c| !c.is_whitespace()) {
        return Vec::new();
    }
    let had_trailing_nl = lf_old.ends_with('\n');
    let old_body = if had_trailing_nl {
        &lf_old[..lf_old.len() - 1]
    } else {
        lf_old
    };
    let old_lines: Vec<&str> = old_body.split('\n').collect();
    if old_lines.is_empty() || old_lines.len() > lf_lines.len() {
        return Vec::new();
    }

    let old_trimmed: Vec<&str> = old_lines
        .iter()
        .map(|l| trim_trailing_horiz_ws(l))
        .collect();
    let old_parsed: Vec<Option<(&str, &str)>> = old_trimmed
        .iter()
        .map(|l| {
            if l.is_empty() {
                None
            } else {
                Some(split_leading_ws(l))
            }
        })
        .collect();
    let old_indents: Vec<&str> = old_parsed
        .iter()
        .filter_map(|p| p.map(|(i, _)| i))
        .collect();
    if old_indents.is_empty() {
        return Vec::new();
    }
    let old_common = longest_common_ws_prefix(&old_indents);

    let max_start = lf_lines.len() - old_lines.len();
    let mut matches = Vec::new();

    for i in 0..=max_start {
        let cand_start_1 = i + 1;
        let cand_end_1 = i + old_lines.len();
        let in_scope = match (start_line, end_line) {
            (Some(s), Some(e)) => cand_start_1 >= s && cand_end_1 <= e,
            (Some(s), None) => cand_start_1.abs_diff(s) <= LINE_HINT_TOLERANCE,
            (None, Some(e)) => cand_end_1 <= e,
            (None, None) => true,
        };
        if !in_scope {
            continue;
        }

        let mut body_ok = true;
        let mut file_indents: Vec<&str> = Vec::with_capacity(old_indents.len());
        let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(old_indents.len());

        for offset in 0..old_lines.len() {
            let f_trimmed = trim_trailing_horiz_ws(lf_lines[i + offset]);
            match old_parsed[offset] {
                None => {
                    if !f_trimmed.is_empty() {
                        body_ok = false;
                        break;
                    }
                }
                Some((o_ind, o_code)) => {
                    if f_trimmed.is_empty() {
                        body_ok = false;
                        break;
                    }
                    let (f_ind, f_code) = split_leading_ws(f_trimmed);
                    if f_code != o_code {
                        body_ok = false;
                        break;
                    }
                    file_indents.push(f_ind);
                    pairs.push((o_ind, f_ind));
                }
            }
        }
        if !body_ok {
            continue;
        }

        let file_common = longest_common_ws_prefix(&file_indents);
        let rel_ok = pairs
            .iter()
            .all(|(o_ind, f_ind)| o_ind[old_common.len()..] == f_ind[file_common.len()..]);
        if !rel_ok {
            continue;
        }

        let start_byte = line_starts[i];
        let last_line_idx = i + old_lines.len() - 1;
        let mut end_byte = line_starts[last_line_idx] + lf_lines[last_line_idx].len();
        if had_trailing_nl && end_byte < lf_text.len() && lf_text.as_bytes()[end_byte] == b'\n' {
            end_byte += 1;
        }

        matches.push(NormalizedCandidate {
            start_byte,
            end_byte,
            start_line: cand_start_1,
            end_line: cand_end_1,
            old_common: old_common.to_string(),
            file_common: file_common.to_string(),
        });
    }

    matches
}
