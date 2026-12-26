//! Hierarchical `.gitignore` rule stack.

use std::fs;
use std::path::Path;

use super::glob::{expand_braces, glob_matches, glob_matches_full, normalize_slashes};

/// Hierarchical `.gitignore` rule stack supporting root and nested `.gitignore` files.
#[derive(Debug, Clone, Default)]
pub struct GitIgnoreStack {
    rules: Vec<GitIgnoreRule>,
}

#[derive(Debug, Clone)]
struct GitIgnoreRule {
    base_dir: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

impl GitIgnoreStack {
    /// Creates a stack and loads `<root>/.gitignore` if present.
    #[must_use]
    pub fn load_for_root(root: &Path) -> Self {
        let mut stack = Self::default();
        stack.push_dir(root, root);
        stack
    }

    /// Loads `<dir>/.gitignore` if present and appends its rules scoped to `dir` relative to `root`.
    pub fn push_dir(&mut self, root: &Path, dir: &Path) {
        let gitignore_path = dir.join(".gitignore");
        let Ok(content) = fs::read_to_string(&gitignore_path) else {
            return;
        };

        let base_dir = match dir.strip_prefix(root) {
            Ok(rel) => normalize_slashes(&rel.to_string_lossy())
                .trim_matches('/')
                .to_string(),
            Err(_) => String::new(),
        };

        for line in content.lines() {
            if let Some(rule) = parse_gitignore_line(&base_dir, line) {
                self.rules.push(rule);
            }
        }
    }

    /// Returns the number of active rules currently loaded in the stack.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Truncates the stack back to a previously recorded [`Self::rule_count`].
    pub fn truncate_rules(&mut self, len: usize) {
        self.rules.truncate(len);
    }

    /// Returns `true` if `rel_path` (relative to the repository root) should be ignored.
    #[must_use]
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        let norm = normalize_slashes(rel_path);
        let trimmed = norm.trim_start_matches("./").trim_matches('/');
        if trimmed.is_empty() {
            return false;
        }

        // Always ignore `.git` directory and anything inside `.git/...`.
        if trimmed.split('/').any(|seg| seg == ".git") {
            return true;
        }

        let mut ignored = false;
        for rule in &self.rules {
            if rule_matches(rule, trimmed, is_dir) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

fn parse_gitignore_line(base_dir: &str, raw_line: &str) -> Option<GitIgnoreRule> {
    let line = strip_trailing_unescaped_whitespace(raw_line.trim_end_matches('\r'));
    if line.is_empty() {
        return None;
    }

    if line.starts_with('#') {
        return None;
    }

    let (negated, rest) = if let Some(stripped) = line.strip_prefix('!') {
        (true, stripped)
    } else {
        (false, line.as_str())
    };

    if rest.is_empty() {
        return None;
    }

    let unescaped = unescape_gitignore_prefix(rest);
    let dir_only = unescaped.ends_with('/');
    let without_trailing = if dir_only {
        unescaped.trim_end_matches('/')
    } else {
        unescaped.as_str()
    };

    if without_trailing.is_empty() {
        return None;
    }

    let anchored = without_trailing.contains('/');
    let pattern = without_trailing.trim_start_matches('/').to_string();
    if pattern.is_empty() {
        return None;
    }

    Some(GitIgnoreRule {
        base_dir: base_dir.to_string(),
        pattern,
        negated,
        dir_only,
        anchored,
    })
}

fn strip_trailing_unescaped_whitespace(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut end = chars.len();

    while end > 0 && (chars[end - 1] == ' ' || chars[end - 1] == '\t') {
        let mut backslashes = 0usize;
        let mut k = end - 1;
        while k > 0 && chars[k - 1] == '\\' {
            backslashes += 1;
            k -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }

    // Unescape `\ ` and `\t` escapes while preserving other characters.
    let mut out = String::with_capacity(end);
    let mut i = 0;
    while i < end {
        if chars[i] == '\\' && i + 1 < end && (chars[i + 1] == ' ' || chars[i + 1] == '\t') {
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn unescape_gitignore_prefix(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\#") {
        format!("#{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\!") {
        format!("!{rest}")
    } else {
        s.to_string()
    }
}

fn rule_matches(rule: &GitIgnoreRule, rel_path: &str, is_dir: bool) -> bool {
    let local_path = if rule.base_dir.is_empty() {
        rel_path
    } else if let Some(rest) = rel_path.strip_prefix(&rule.base_dir) {
        if let Some(sub) = rest.strip_prefix('/') {
            sub
        } else {
            return false;
        }
    } else {
        return false;
    };

    if local_path.is_empty() {
        return false;
    }

    // Check strict target match first.
    let self_matches = if rule.dir_only && !is_dir {
        false
    } else {
        match_local_pattern(rule, local_path)
    };
    if self_matches {
        return true;
    }

    // For non-negated rules, if any ancestor directory of `local_path` matches,
    // the file inside that ignored directory is also ignored.
    if !rule.negated {
        let mut search = local_path;
        while let Some(slash_idx) = search.rfind('/') {
            let ancestor = &search[..slash_idx];
            if match_local_pattern(rule, ancestor) {
                return true;
            }
            search = ancestor;
        }
    }

    false
}

fn match_local_pattern(rule: &GitIgnoreRule, candidate: &str) -> bool {
    if rule.anchored {
        let expanded = expand_braces(&rule.pattern);
        expanded.iter().any(|p| glob_matches_full(p, candidate))
    } else {
        glob_matches(&rule.pattern, candidate)
    }
}
