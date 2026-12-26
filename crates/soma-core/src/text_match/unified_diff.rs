//! Multi-hunk LCS unified diff generator.

use std::fmt::Write as _;

const MAX_LCS_CELLS: usize = 400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

/// Builds a multi-hunk unified diff between `old_text` and `new_text`.
///
/// Returns an empty string if `old_text == new_text`.
/// Uses exact LCS diff when the changed-region line product is within bounds
/// (`<= 400_000`), falling back to a common-prefix/common-suffix single hunk
/// for very large files so memory remains bounded.
#[must_use]
pub fn build_multi_hunk_unified_diff(
    path: &str,
    old_text: &str,
    new_text: &str,
    context_lines: usize,
) -> String {
    if old_text == new_text {
        return String::new();
    }

    let old_lines: Vec<&str> = split_diff_lines(old_text);
    let new_lines: Vec<&str> = split_diff_lines(new_text);

    let ops = compute_diff_ops(&old_lines, &new_lines);
    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            DiffOp::Equal(_, _) => None,
            DiffOp::Delete(_) | DiffOp::Insert(_) => Some(idx),
        })
        .collect();

    if changed_indices.is_empty() {
        return String::new();
    }

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for &idx in &changed_indices {
        let start = idx.saturating_sub(context_lines);
        let end = (idx + context_lines).min(ops.len() - 1);
        if let Some(last) = hunks.last_mut()
            && start <= last.1 + 1
        {
            last.1 = last.1.max(end);
        } else {
            hunks.push((start, end));
        }
    }

    let mut out = String::new();
    let _ = writeln!(out, "--- a/{path}");
    let _ = writeln!(out, "+++ b/{path}");

    for (start_op, end_op) in hunks {
        let (old_start, old_len, new_start, new_len) = compute_hunk_header(&ops, start_op, end_op);
        let _ = writeln!(out, "@@ -{old_start},{old_len} +{new_start},{new_len} @@");
        for op in &ops[start_op..=end_op] {
            match *op {
                DiffOp::Equal(oi, _) => {
                    let _ = writeln!(out, " {}", old_lines[oi]);
                }
                DiffOp::Delete(oi) => {
                    let _ = writeln!(out, "-{}", old_lines[oi]);
                }
                DiffOp::Insert(ni) => {
                    let _ = writeln!(out, "+{}", new_lines[ni]);
                }
            }
        }
    }

    out
}

fn split_diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.lines().collect()
    }
}

fn compute_diff_ops(old_lines: &[&str], new_lines: &[&str]) -> Vec<DiffOp> {
    let old_total = old_lines.len();
    let new_total = new_lines.len();

    let mut prefix = 0usize;
    while prefix < old_total && prefix < new_total && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_total - prefix)
        && suffix < (new_total - prefix)
        && old_lines[old_total - 1 - suffix] == new_lines[new_total - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_total - suffix;
    let new_mid_end = new_total - suffix;
    let m = old_mid_end - prefix;
    let n = new_mid_end - prefix;

    let mut ops = Vec::with_capacity(old_total.max(new_total));
    for i in 0..prefix {
        ops.push(DiffOp::Equal(i, i));
    }

    if m == 0 {
        for j in prefix..new_mid_end {
            ops.push(DiffOp::Insert(j));
        }
    } else if n == 0 {
        for i in prefix..old_mid_end {
            ops.push(DiffOp::Delete(i));
        }
    } else if m.saturating_mul(n) <= MAX_LCS_CELLS {
        compute_lcs_mid_ops(
            &old_lines[prefix..old_mid_end],
            &new_lines[prefix..new_mid_end],
            prefix,
            prefix,
            &mut ops,
        );
    } else {
        // Bounded memory fallback: single hunk over the differing middle region.
        for i in prefix..old_mid_end {
            ops.push(DiffOp::Delete(i));
        }
        for j in prefix..new_mid_end {
            ops.push(DiffOp::Insert(j));
        }
    }

    for k in 0..suffix {
        ops.push(DiffOp::Equal(old_mid_end + k, new_mid_end + k));
    }

    ops
}

fn compute_lcs_mid_ops(
    old_mid: &[&str],
    new_mid: &[&str],
    old_offset: usize,
    new_offset: usize,
    ops: &mut Vec<DiffOp>,
) {
    let m = old_mid.len();
    let n = new_mid.len();
    let cols = n + 1;
    let mut table = vec![0u32; (m + 1) * cols];

    for i in (0..m).rev() {
        for j in (0..n).rev() {
            table[i * cols + j] = if old_mid[i] == new_mid[j] {
                table[(i + 1) * cols + (j + 1)] + 1
            } else {
                table[(i + 1) * cols + j].max(table[i * cols + (j + 1)])
            };
        }
    }

    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if old_mid[i] == new_mid[j] {
            ops.push(DiffOp::Equal(old_offset + i, new_offset + j));
            i += 1;
            j += 1;
        } else if table[(i + 1) * cols + j] >= table[i * cols + (j + 1)] {
            ops.push(DiffOp::Delete(old_offset + i));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new_offset + j));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete(old_offset + i));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert(new_offset + j));
        j += 1;
    }
}

fn compute_hunk_header(
    ops: &[DiffOp],
    start_op: usize,
    end_op: usize,
) -> (usize, usize, usize, usize) {
    let mut old_before = 0usize;
    let mut new_before = 0usize;
    for op in &ops[..start_op] {
        match op {
            DiffOp::Equal(_, _) => {
                old_before += 1;
                new_before += 1;
            }
            DiffOp::Delete(_) => old_before += 1,
            DiffOp::Insert(_) => new_before += 1,
        }
    }

    let mut old_len = 0usize;
    let mut new_len = 0usize;
    let mut first_old: Option<usize> = None;
    let mut first_new: Option<usize> = None;

    for op in &ops[start_op..=end_op] {
        match *op {
            DiffOp::Equal(oi, ni) => {
                if first_old.is_none() {
                    first_old = Some(oi);
                }
                if first_new.is_none() {
                    first_new = Some(ni);
                }
                old_len += 1;
                new_len += 1;
            }
            DiffOp::Delete(oi) => {
                if first_old.is_none() {
                    first_old = Some(oi);
                }
                old_len += 1;
            }
            DiffOp::Insert(ni) => {
                if first_new.is_none() {
                    first_new = Some(ni);
                }
                new_len += 1;
            }
        }
    }

    let old_start = match first_old {
        Some(oi) => oi + 1,
        None => old_before,
    };
    let new_start = match first_new {
        Some(ni) => ni + 1,
        None => new_before,
    };

    (old_start, old_len, new_start, new_len)
}
