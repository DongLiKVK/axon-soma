//! Path glob matching with brace expansion.

const MAX_BRACE_EXPANSIONS: usize = 256;

/// Matches a relative path against a glob pattern.
///
/// Normalizes `\` to `/`, supports `*` (within segment), `?` (single non-`/` char),
/// `**` (zero or more path segments), and `{a,b,c}` brace expansion.
/// If a pattern has no `/`, it also matches against the path's basename.
#[must_use]
pub fn glob_matches(pattern: &str, rel_path: &str) -> bool {
    let norm_pat = normalize_slashes(pattern);
    let norm_path = normalize_slashes(rel_path);
    let trimmed_path = norm_path.trim_start_matches("./");
    let basename = trimmed_path.rsplit('/').next().unwrap_or(trimmed_path);

    let expanded = expand_braces(&norm_pat);
    for pat in expanded {
        if glob_matches_full(&pat, trimmed_path) {
            return true;
        }
        if !pat.contains('/') && glob_matches_full(&pat, basename) {
            return true;
        }
    }
    false
}

pub(super) fn normalize_slashes(s: &str) -> String {
    if s.contains('\\') {
        s.replace('\\', "/")
    } else {
        s.to_string()
    }
}

pub(super) fn expand_braces(pattern: &str) -> Vec<String> {
    let mut results = vec![pattern.to_string()];
    let mut i = 0;

    while i < results.len() {
        let current = results[i].clone();
        if let Some((open, close, parts)) = find_first_brace_group(&current) {
            let prefix = &current[..open];
            let suffix = &current[close + 1..];
            if results.len() - 1 + parts.len() > MAX_BRACE_EXPANSIONS {
                i += 1;
                continue;
            }
            results.remove(i);
            for (offset, part) in parts.into_iter().enumerate() {
                let mut combined = String::with_capacity(prefix.len() + part.len() + suffix.len());
                combined.push_str(prefix);
                combined.push_str(&part);
                combined.push_str(suffix);
                results.insert(i + offset, combined);
            }
        } else {
            i += 1;
        }
    }

    results
}

fn find_first_brace_group(s: &str) -> Option<(usize, usize, Vec<String>)> {
    let bytes = s.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'{' {
            let open = idx;
            let mut depth = 0usize;
            let mut part_start = open + 1;
            let mut parts = Vec::new();
            let mut j = open;
            while j < bytes.len() {
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            parts.push(s[part_start..j].to_string());
                            if parts.len() > 1 {
                                return Some((open, j, parts));
                            }
                            break;
                        }
                    }
                    b',' if depth == 1 => {
                        parts.push(s[part_start..j].to_string());
                        part_start = j + 1;
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        idx += 1;
    }
    None
}

pub(super) fn glob_matches_full(pattern: &str, path: &str) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect()
    };

    let m = pat_segs.len();
    let n = path_segs.len();
    let mut dp = vec![false; n + 1];
    let mut next_dp = vec![false; n + 1];
    dp[0] = true;

    for &pat_seg in &pat_segs {
        next_dp.fill(false);
        if pat_seg == "**" {
            let mut any_prev = false;
            for j in 0..=n {
                if dp[j] {
                    any_prev = true;
                }
                next_dp[j] = any_prev;
            }
        } else {
            for j in 0..n {
                if dp[j] && segment_matches(pat_seg, path_segs[j]) {
                    next_dp[j + 1] = true;
                }
            }
        }
        std::mem::swap(&mut dp, &mut next_dp);
    }

    let _ = m;
    dp[n]
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}
