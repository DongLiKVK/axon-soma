//! Structured unified-diff parser so desktop/TUI clients do not duplicate diff parsing.

use serde::{Deserialize, Serialize};

/// Aggregate statistics across a parsed unified diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSummary {
    pub file_count: usize,
    pub additions: usize,
    pub deletions: usize,
}

/// One line inside a unified diff hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedDiffLine {
    /// One of `"add"`, `"del"`, `"ctx"`, or `"meta"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<usize>,
    pub text: String,
}

/// One hunk belonging to a parsed file diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedDiffHunk {
    pub header: String,
    pub lines: Vec<ParsedDiffLine>,
}

/// Parsed unified diff for a single repository file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedDiffFile {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
    pub hunks: Vec<ParsedDiffHunk>,
}

/// Parses raw `git diff` unified text into structured file/hunk records and aggregate counts.
#[must_use]
pub fn parse_unified_diff(diff_text: &str) -> (DiffSummary, Vec<ParsedDiffFile>) {
    let mut files: Vec<ParsedDiffFile> = Vec::new();
    let mut current_file: Option<ParsedDiffFile> = None;
    let mut current_hunk: Option<ParsedDiffHunk> = None;
    let mut old_ln: usize = 0;
    let mut new_ln: usize = 0;

    let flush_hunk = |file: &mut Option<ParsedDiffFile>, hunk: &mut Option<ParsedDiffHunk>| {
        if let (Some(f), Some(h)) = (file.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };
    let flush_file = |files: &mut Vec<ParsedDiffFile>,
                      file: &mut Option<ParsedDiffFile>,
                      hunk: &mut Option<ParsedDiffHunk>| {
        flush_hunk(file, hunk);
        if let Some(f) = file.take() {
            files.push(f);
        }
    };

    for raw_line in diff_text.lines() {
        if let Some(rest) = raw_line.strip_prefix("diff --git ") {
            flush_file(&mut files, &mut current_file, &mut current_hunk);
            let path = rest
                .split_whitespace()
                .nth(1)
                .map(|p| p.strip_prefix("b/").unwrap_or(p))
                .unwrap_or(rest)
                .to_string();
            current_file = Some(ParsedDiffFile {
                path,
                additions: 0,
                deletions: 0,
                hunks: Vec::new(),
            });
            continue;
        }
        if let Some(rest) = raw_line.strip_prefix("+++ ") {
            let candidate = rest.trim();
            if candidate != "/dev/null" {
                let path = candidate
                    .strip_prefix("b/")
                    .unwrap_or(candidate)
                    .to_string();
                if let Some(f) = current_file.as_mut() {
                    f.path = path;
                } else {
                    current_file = Some(ParsedDiffFile {
                        path,
                        additions: 0,
                        deletions: 0,
                        hunks: Vec::new(),
                    });
                }
            }
            continue;
        }
        if raw_line.starts_with("--- ")
            || raw_line.starts_with("index ")
            || raw_line.starts_with("new file mode ")
            || raw_line.starts_with("deleted file mode ")
            || raw_line.starts_with("similarity index ")
            || raw_line.starts_with("rename from ")
            || raw_line.starts_with("rename to ")
        {
            continue;
        }
        if raw_line.starts_with("@@ ") {
            flush_hunk(&mut current_file, &mut current_hunk);
            if current_file.is_none() {
                current_file = Some(ParsedDiffFile {
                    path: "patch".to_string(),
                    additions: 0,
                    deletions: 0,
                    hunks: Vec::new(),
                });
            }
            let (o, n) = parse_hunk_starts(raw_line);
            old_ln = o;
            new_ln = n;
            current_hunk = Some(ParsedDiffHunk {
                header: raw_line.to_string(),
                lines: Vec::new(),
            });
            continue;
        }
        let Some(hunk) = current_hunk.as_mut() else {
            continue;
        };
        if let Some(text) = raw_line.strip_prefix('+') {
            if let Some(f) = current_file.as_mut() {
                f.additions += 1;
            }
            hunk.lines.push(ParsedDiffLine {
                kind: "add".to_string(),
                old_line: None,
                new_line: Some(new_ln),
                text: text.to_string(),
            });
            new_ln += 1;
        } else if let Some(text) = raw_line.strip_prefix('-') {
            if let Some(f) = current_file.as_mut() {
                f.deletions += 1;
            }
            hunk.lines.push(ParsedDiffLine {
                kind: "del".to_string(),
                old_line: Some(old_ln),
                new_line: None,
                text: text.to_string(),
            });
            old_ln += 1;
        } else if let Some(text) = raw_line.strip_prefix(' ') {
            hunk.lines.push(ParsedDiffLine {
                kind: "ctx".to_string(),
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                text: text.to_string(),
            });
            old_ln += 1;
            new_ln += 1;
        } else if raw_line.starts_with('\\') {
            hunk.lines.push(ParsedDiffLine {
                kind: "meta".to_string(),
                old_line: None,
                new_line: None,
                text: raw_line.to_string(),
            });
        }
    }

    flush_file(&mut files, &mut current_file, &mut current_hunk);
    let summary = DiffSummary {
        file_count: files.len(),
        additions: files.iter().map(|f| f.additions).sum(),
        deletions: files.iter().map(|f| f.deletions).sum(),
    };
    (summary, files)
}

fn parse_hunk_starts(header: &str) -> (usize, usize) {
    let inner = header
        .strip_prefix("@@ ")
        .and_then(|s| s.split(" @@").next())
        .unwrap_or("");
    let mut old_start = 1usize;
    let mut new_start = 1usize;
    for tok in inner.split_whitespace() {
        if let Some(rest) = tok.strip_prefix('-') {
            let num = rest.split(',').next().unwrap_or("1");
            old_start = num.parse::<usize>().unwrap_or(1);
        } else if let Some(rest) = tok.strip_prefix('+') {
            let num = rest.split(',').next().unwrap_or("1");
            new_start = num.parse::<usize>().unwrap_or(1);
        }
    }
    (old_start, new_start)
}
