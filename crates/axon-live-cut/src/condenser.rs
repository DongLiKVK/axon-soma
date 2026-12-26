use serde::{Deserialize, Serialize};

use crate::shadow::truncate_utf8_bytes;

const MAX_WARNING_BLOCKS: usize = 20;
const MAX_FAILURE_BLOCKS: usize = 12;
const MAX_LINES_PER_FAILURE_BLOCK: usize = 25;
const MAX_HUNKS_PER_DIFF_FILE: usize = 8;
const MAX_PREVIEW_CHANGES_PER_SIDE: usize = 2;
const MAX_DIFF_PREVIEW_LINE_CHARS: usize = 120;

/// Recognized structured tool output formats eligible for semantic condensation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    CargoBuildOrTest,
    PythonTest,
    TypeScriptOrJs,
    GitDiff,
    Generic,
}

impl OutputKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CargoBuildOrTest => "cargo_build_or_test",
            Self::PythonTest => "python_test",
            Self::TypeScriptOrJs => "typescript_or_js",
            Self::GitDiff => "git_diff",
            Self::Generic => "generic",
        }
    }
}

/// Deterministic condensed summary of a structured tool output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CondensedOutput {
    pub kind: OutputKind,
    pub condensed: String,
    pub original_bytes: usize,
    pub condensed_bytes: usize,
    pub original_lines: usize,
    pub condensed_lines: usize,
    pub compression_ratio_pct: u32,
}

/// Classifies tool output into a structured kind using strict markers to avoid
/// false positives on short or synthetic diagnostic strings.
#[must_use]
pub fn detect_output_kind(tool_name: &str, raw: &str) -> OutputKind {
    if is_git_diff(tool_name, raw) {
        return OutputKind::GitDiff;
    }
    if is_cargo_output(raw) {
        return OutputKind::CargoBuildOrTest;
    }
    if is_python_test_output(raw) {
        return OutputKind::PythonTest;
    }
    if is_ts_js_output(raw) {
        return OutputKind::TypeScriptOrJs;
    }
    OutputKind::Generic
}

/// Condenses structured tool output deterministically while preserving exit codes,
/// diagnostics, `file:line` pointers, failure lists, and summary lines.
///
/// Returns `None` for [`OutputKind::Generic`] outputs.
#[must_use]
pub fn condense_tool_output(
    tool_name: &str,
    raw: &str,
    max_bytes: usize,
) -> Option<CondensedOutput> {
    let kind = detect_output_kind(tool_name, raw);
    if kind == OutputKind::Generic {
        return None;
    }

    let original_bytes = raw.len();
    let original_lines = raw.lines().count();

    let body = match kind {
        OutputKind::CargoBuildOrTest => condense_cargo(raw),
        OutputKind::PythonTest => condense_python(raw),
        OutputKind::TypeScriptOrJs => condense_ts_js(raw),
        OutputKind::GitDiff => condense_git_diff(raw),
        OutputKind::Generic => return None,
    };

    let condensed = if max_bytes == 0 {
        String::new()
    } else if body.len() > max_bytes {
        truncate_utf8_bytes(&body, max_bytes)
    } else {
        body
    };
    let condensed_bytes = condensed.len();
    let condensed_lines = condensed.lines().count();
    let compression_ratio_pct = if original_bytes == 0 || condensed_bytes >= original_bytes {
        0
    } else {
        (((original_bytes - condensed_bytes) as u64) * 100 / (original_bytes as u64)) as u32
    };

    Some(CondensedOutput {
        kind,
        condensed,
        original_bytes,
        condensed_bytes,
        original_lines,
        condensed_lines,
        compression_ratio_pct,
    })
}

fn is_git_diff(tool_name: &str, raw: &str) -> bool {
    let has_diff_header = raw.contains("diff --git ");
    let has_hunk = raw.contains("@@ ");
    let has_minus = raw.contains("--- ");
    (tool_name == "git_diff" && (has_diff_header || has_hunk))
        || (has_diff_header && (has_hunk || has_minus))
}

fn is_cargo_output(raw: &str) -> bool {
    let has_cargo_line = raw.lines().any(|line| {
        let t = line.trim_start();
        t.starts_with("Compiling ")
            || t.starts_with("Checking ")
            || t.starts_with("Documenting ")
            || t.starts_with("Finished ")
            || t.starts_with("Running unittests ")
            || t.starts_with("Running tests/")
            || t.starts_with("Doc-tests ")
    });
    if has_cargo_line {
        return true;
    }
    if raw.contains("test result:")
        && (raw.contains("running ") || raw.contains("... ok") || raw.contains("... FAILED"))
    {
        return true;
    }
    raw.contains("error[E") && raw.contains("--> ")
}

fn is_python_test_output(raw: &str) -> bool {
    if raw.contains("=== test session starts ===")
        || raw.contains("=== FAILURES ===")
        || raw.contains("=== ERRORS ===")
        || raw.contains("short test summary info")
        || (raw.contains("collected ") && raw.contains(" item"))
    {
        return true;
    }
    if raw.contains("Ran ")
        && raw.contains(" test")
        && (raw.contains("\nOK") || raw.contains("FAILED ("))
    {
        return true;
    }
    let pytest_hits = raw
        .lines()
        .filter(|line| {
            line.contains("::test_") && (line.contains(" PASSED") || line.contains(" FAILED"))
        })
        .count();
    pytest_hits >= 2
}

fn contains_ts_error_code(raw: &str) -> bool {
    let mut rest = raw;
    while let Some(idx) = rest.find("error TS") {
        let after = &rest[idx + "error TS".len()..];
        let mut bytes = after.bytes();
        if bytes.next().is_some_and(|b| b.is_ascii_digit())
            && bytes.next().is_some_and(|b| b.is_ascii_digit())
            && bytes.next().is_some_and(|b| b.is_ascii_digit())
            && bytes.next().is_some_and(|b| b.is_ascii_digit())
        {
            return true;
        }
        rest = after;
    }
    false
}

fn is_ts_js_output(raw: &str) -> bool {
    if contains_ts_error_code(raw) {
        return true;
    }
    if (raw.contains("Test Files ") || raw.contains("Test Suites:"))
        && (raw.contains("passed") || raw.contains("failed"))
    {
        return true;
    }
    raw.contains("FAIL ")
        && (raw.contains("PASS ")
            || raw.contains("✓ ")
            || raw.contains("× ")
            || raw.contains("❯ ")
            || raw.contains("● "))
}

fn is_exit_code_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("exit_code=") || t.contains(" exit_code=")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

// ---------------------------------------------------------------------------
// Cargo (`cargo test` / `cargo check` / `cargo clippy`)
// ---------------------------------------------------------------------------

fn is_cargo_noise_line(trimmed: &str) -> bool {
    trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Checking ")
        || trimmed.starts_with("Downloading ")
        || trimmed.starts_with("Downloaded ")
        || trimmed.starts_with("Updating ")
        || trimmed.starts_with("Locking ")
        || trimmed.starts_with("Fresh ")
        || trimmed.starts_with("Documenting ")
        || trimmed.starts_with("Blocking waiting for file lock")
        || trimmed.starts_with("Finished ")
        || trimmed.starts_with("Running unittests ")
        || trimmed.starts_with("Running tests/")
        || trimmed.starts_with("Running ")
        || trimmed.starts_with("Doc-tests ")
        || (trimmed.starts_with("running ") && trimmed.contains(" test"))
        || (trimmed.starts_with("test ")
            && (trimmed.ends_with(" ... ok") || trimmed.ends_with(" ... ignored")))
}

fn is_rust_diag_continuation(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("--> ")
        || t.starts_with('|')
        || t.starts_with("= note:")
        || t.starts_with("= help:")
        || t.starts_with(":::")
        || (line
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b' ')
            .count()
            > 0
            && line.contains(" |"))
}

fn condense_cargo(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut stripped_build_lines = 0usize;
    let mut stripped_passed_tests = 0usize;
    let mut warning_blocks_kept = 0usize;
    let mut warning_blocks_dropped = 0usize;
    let mut failure_blocks_kept = 0usize;
    let mut failure_blocks_dropped = 0usize;

    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if is_exit_code_line(trimmed) || trimmed == "[stderr]" {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        if trimmed.starts_with("error[E")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("error[")
        {
            out.push(line.to_string());
            i += 1;
            let mut diag_lines = 0usize;
            while i < lines.len() && diag_lines < 20 {
                let next = lines[i];
                let nt = next.trim();
                if nt.is_empty() {
                    break;
                }
                if is_rust_diag_continuation(next)
                    || nt.starts_with("note:")
                    || nt.starts_with("help:")
                {
                    out.push(next.to_string());
                    diag_lines += 1;
                    i += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        if trimmed.starts_with("warning:") || trimmed.starts_with("warning[") {
            let mut block: Vec<&str> = vec![line];
            let mut has_span = false;
            let mut j = i + 1;
            while j < lines.len() && block.len() < 12 {
                let next = lines[j];
                let nt = next.trim();
                if nt.is_empty() {
                    break;
                }
                if nt.starts_with("--> ") {
                    has_span = true;
                }
                if is_rust_diag_continuation(next)
                    || nt.starts_with("note:")
                    || nt.starts_with("help:")
                {
                    block.push(next);
                    j += 1;
                } else {
                    break;
                }
            }
            if has_span {
                if warning_blocks_kept < MAX_WARNING_BLOCKS {
                    for bl in block {
                        out.push(bl.to_string());
                    }
                    warning_blocks_kept += 1;
                } else {
                    warning_blocks_dropped += 1;
                }
            } else if trimmed.contains("generated ") && trimmed.contains("warning") {
                out.push(line.to_string());
            } else {
                stripped_build_lines += 1;
            }
            i = j;
            continue;
        }
        if trimmed.starts_with("test ") && trimmed.contains("FAILED") {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        if trimmed.starts_with("---- ") && trimmed.ends_with(" stdout ----") {
            if failure_blocks_kept < MAX_FAILURE_BLOCKS {
                out.push(line.to_string());
                i += 1;
                let mut taken = 0usize;
                let mut skipped_in_block = 0usize;
                while i < lines.len() {
                    let next = lines[i];
                    let nt = next.trim();
                    if nt == "failures:"
                        || (nt.starts_with("---- ") && nt.ends_with(" stdout ----"))
                        || nt.starts_with("test result:")
                    {
                        break;
                    }
                    if !nt.is_empty() {
                        if taken < MAX_LINES_PER_FAILURE_BLOCK {
                            out.push(next.to_string());
                            taken += 1;
                        } else {
                            skipped_in_block += 1;
                        }
                    }
                    i += 1;
                }
                if skipped_in_block > 0 {
                    out.push(format!(
                        "  ... ({skipped_in_block} lines omitted in failure block)"
                    ));
                }
                failure_blocks_kept += 1;
            } else {
                failure_blocks_dropped += 1;
                i += 1;
                while i < lines.len() {
                    let nt = lines[i].trim();
                    if nt == "failures:"
                        || (nt.starts_with("---- ") && nt.ends_with(" stdout ----"))
                        || nt.starts_with("test result:")
                    {
                        break;
                    }
                    i += 1;
                }
            }
            continue;
        }
        if trimmed == "failures:" {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        if trimmed.starts_with("test result:") {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        if is_cargo_noise_line(trimmed) {
            if trimmed.starts_with("test ") && trimmed.ends_with(" ... ok") {
                stripped_passed_tests += 1;
            } else {
                stripped_build_lines += 1;
            }
            i += 1;
            continue;
        }
        // Preserve failing test names listed right after a `failures:` line and panic lines.
        let prev_is_failures_list = out.last().is_some_and(|l| {
            let lt = l.trim();
            lt == "failures:" || lt.contains("::")
        });
        if trimmed.contains("panicked at")
            || trimmed.starts_with("thread '")
            || trimmed.starts_with("left:")
            || trimmed.starts_with("right:")
            || trimmed.starts_with("assertion")
            || (prev_is_failures_list && trimmed.contains("::") && !trimmed.contains(' '))
        {
            out.push(line.to_string());
        } else {
            stripped_build_lines += 1;
        }
        i += 1;
    }

    if warning_blocks_dropped > 0 {
        out.push(format!(
            "... ({warning_blocks_dropped} additional warning block(s) omitted)"
        ));
    }
    if failure_blocks_dropped > 0 {
        out.push(format!(
            "... ({failure_blocks_dropped} additional failure block(s) omitted)"
        ));
    }

    let mut header = format!(
        "[condensed:cargo | stripped_passed={stripped_passed_tests} stripped_noise={stripped_build_lines} raw_lines={}]",
        lines.len()
    );
    if !out.is_empty() {
        header.push('\n');
        header.push_str(&out.join("\n"));
    }
    header
}

// ---------------------------------------------------------------------------
// Python (`pytest` / `unittest`)
// ---------------------------------------------------------------------------

fn is_python_noise_line(trimmed: &str) -> bool {
    trimmed.starts_with("platform ")
        || trimmed.starts_with("cachedir:")
        || trimmed.starts_with("rootdir:")
        || trimmed.starts_with("configfile:")
        || trimmed.starts_with("plugins:")
        || trimmed.starts_with("collecting ")
        || trimmed.starts_with("collected ")
        || (trimmed.contains("::test_") && trimmed.contains(" PASSED"))
        || trimmed.ends_with(" ... ok")
        || trimmed.starts_with("----")
        || (!trimmed.is_empty()
            && trimmed
                .chars()
                .all(|c| c == '.' || c == 's' || c == 'x' || c == 'F' || c == 'E'))
}

fn is_pytest_section_header(trimmed: &str, keyword: &str) -> bool {
    trimmed.starts_with("===") && trimmed.contains(keyword) && trimmed.ends_with("===")
}

fn is_pytest_summary_line(trimmed: &str) -> bool {
    let low = trimmed.to_ascii_lowercase();
    (low.contains(" passed") || low.contains(" failed") || low.contains(" error"))
        && (low.contains(" in ") || low.starts_with("==="))
        || trimmed.starts_with("Ran ") && trimmed.contains(" test")
        || trimmed == "OK"
        || trimmed.starts_with("FAILED (")
}

fn condense_python(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut stripped_passed = 0usize;
    let mut stripped_noise = 0usize;
    let mut in_failure_section = false;
    let mut in_summary_section = false;
    let mut in_traceback = false;
    let mut block_lines = 0usize;
    let mut blocks_kept = 0usize;
    let mut blocks_dropped = 0usize;

    for line in &lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_traceback = false;
            continue;
        }
        if is_exit_code_line(trimmed) || trimmed == "[stderr]" {
            out.push((*line).to_string());
            continue;
        }
        if is_pytest_section_header(trimmed, "FAILURES")
            || is_pytest_section_header(trimmed, "ERRORS")
        {
            in_failure_section = true;
            in_summary_section = false;
            out.push((*line).to_string());
            continue;
        }
        if is_pytest_section_header(trimmed, "short test summary info") {
            in_failure_section = false;
            in_summary_section = true;
            out.push((*line).to_string());
            continue;
        }
        if is_pytest_summary_line(trimmed) {
            in_failure_section = false;
            in_summary_section = false;
            in_traceback = false;
            out.push((*line).to_string());
            continue;
        }
        if trimmed.starts_with("===") && trimmed.ends_with("===") {
            in_failure_section = false;
            in_summary_section = false;
            stripped_noise += 1;
            continue;
        }
        if in_summary_section {
            if trimmed.starts_with("FAILED ")
                || trimmed.starts_with("ERROR ")
                || trimmed.starts_with("SKIPPED ")
            {
                out.push((*line).to_string());
            } else {
                stripped_noise += 1;
            }
            continue;
        }
        if in_failure_section {
            if trimmed.starts_with("___") && trimmed.ends_with("___") {
                if blocks_kept < MAX_FAILURE_BLOCKS {
                    out.push((*line).to_string());
                    blocks_kept += 1;
                    block_lines = 0;
                } else {
                    blocks_dropped += 1;
                }
                continue;
            }
            if blocks_kept <= MAX_FAILURE_BLOCKS
                && blocks_dropped == 0
                && (block_lines < MAX_LINES_PER_FAILURE_BLOCK
                    || trimmed.starts_with("E   ")
                    || trimmed.contains(".py:"))
            {
                out.push((*line).to_string());
                block_lines += 1;
            }
            continue;
        }
        // unittest failure / traceback blocks
        if trimmed.starts_with("FAIL:")
            || trimmed.starts_with("ERROR:")
            || trimmed.starts_with("Traceback (most recent call last):")
        {
            if blocks_kept < MAX_FAILURE_BLOCKS {
                in_traceback = true;
                block_lines = 1;
                blocks_kept += 1;
                out.push((*line).to_string());
            } else {
                blocks_dropped += 1;
            }
            continue;
        }
        if in_traceback {
            if block_lines < MAX_LINES_PER_FAILURE_BLOCK
                || trimmed.starts_with("AssertionError")
                || trimmed.starts_with("File \"")
            {
                out.push((*line).to_string());
                block_lines += 1;
            }
            continue;
        }
        if trimmed.contains(" FAILED") && trimmed.contains("::test_") {
            out.push((*line).to_string());
            continue;
        }
        if is_python_noise_line(trimmed) {
            if (trimmed.contains("::test_") && trimmed.contains(" PASSED"))
                || trimmed.ends_with(" ... ok")
            {
                stripped_passed += 1;
            } else {
                stripped_noise += 1;
            }
            continue;
        }
        stripped_noise += 1;
    }

    if blocks_dropped > 0 {
        out.push(format!(
            "... ({blocks_dropped} additional failure block(s) omitted)"
        ));
    }

    let mut header = format!(
        "[condensed:python | stripped_passed={stripped_passed} stripped_noise={stripped_noise} raw_lines={}]",
        lines.len()
    );
    if !out.is_empty() {
        header.push('\n');
        header.push_str(&out.join("\n"));
    }
    header
}

// ---------------------------------------------------------------------------
// TypeScript / JavaScript (`tsc` / `vitest` / `jest`)
// ---------------------------------------------------------------------------

fn is_ts_js_noise_line(trimmed: &str) -> bool {
    trimmed.starts_with("PASS ")
        || trimmed.starts_with("✓ ")
        || trimmed.starts_with("√ ")
        || trimmed.starts_with("○ ")
        || trimmed.starts_with("RUN ")
        || trimmed.starts_with("Start at ")
        || trimmed.starts_with("stdout |")
}

fn is_ts_js_summary_line(trimmed: &str) -> bool {
    trimmed.starts_with("Test Files ")
        || trimmed.starts_with("Test Suites:")
        || trimmed.starts_with("Tests:")
        || trimmed.starts_with("Tests ")
        || trimmed.starts_with("Duration ")
        || trimmed.starts_with("Time:")
        || trimmed.starts_with("Snapshots:")
        || (trimmed.starts_with("Found ") && trimmed.contains(" error"))
}

fn condense_ts_js(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut stripped_passed = 0usize;
    let mut stripped_noise = 0usize;
    let mut in_ts_error = false;
    let mut in_fail_block = false;
    let mut fail_block_lines = 0usize;
    let mut emitted_stack_frame = false;

    for line in &lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_ts_error = false;
            continue;
        }
        if is_exit_code_line(trimmed) || trimmed == "[stderr]" {
            out.push((*line).to_string());
            continue;
        }
        if contains_ts_error_code(trimmed) {
            in_ts_error = true;
            in_fail_block = false;
            out.push((*line).to_string());
            continue;
        }
        if is_ts_js_summary_line(trimmed) {
            in_ts_error = false;
            in_fail_block = false;
            out.push((*line).to_string());
            continue;
        }
        if trimmed.starts_with("FAIL ")
            || trimmed.starts_with("● ")
            || trimmed.starts_with("× ")
            || trimmed.starts_with("❯ ")
        {
            in_fail_block = true;
            in_ts_error = false;
            fail_block_lines = 0;
            emitted_stack_frame = false;
            out.push((*line).to_string());
            continue;
        }
        if in_ts_error {
            if line.starts_with(' ') || line.starts_with('\t') {
                out.push((*line).to_string());
                continue;
            }
            in_ts_error = false;
        }
        if is_ts_js_noise_line(trimmed) {
            in_fail_block = false;
            if trimmed.starts_with("PASS ")
                || trimmed.starts_with("✓ ")
                || trimmed.starts_with("√ ")
            {
                stripped_passed += 1;
            } else {
                stripped_noise += 1;
            }
            continue;
        }
        if in_fail_block {
            let is_stack_frame = trimmed.starts_with("at ") || trimmed.starts_with("❯ ");
            if is_stack_frame {
                if !emitted_stack_frame {
                    out.push((*line).to_string());
                    emitted_stack_frame = true;
                    fail_block_lines += 1;
                } else {
                    stripped_noise += 1;
                }
                continue;
            }
            if fail_block_lines < MAX_LINES_PER_FAILURE_BLOCK
                && (trimmed.starts_with("Expected:")
                    || trimmed.starts_with("Received:")
                    || trimmed.starts_with("AssertionError")
                    || trimmed.starts_with("Error:")
                    || trimmed.starts_with("TypeError:")
                    || trimmed.starts_with("ReferenceError:")
                    || trimmed.starts_with("- ")
                    || trimmed.starts_with("+ ")
                    || trimmed.contains("expect(")
                    || trimmed.contains("--> "))
            {
                out.push((*line).to_string());
                fail_block_lines += 1;
                continue;
            }
            stripped_noise += 1;
            continue;
        }
        stripped_noise += 1;
    }

    let mut header = format!(
        "[condensed:ts_js | stripped_passed={stripped_passed} stripped_noise={stripped_noise} raw_lines={}]",
        lines.len()
    );
    if !out.is_empty() {
        header.push('\n');
        header.push_str(&out.join("\n"));
    }
    header
}

// ---------------------------------------------------------------------------
// Git Diff (`git diff`)
// ---------------------------------------------------------------------------

struct DiffFileSummary {
    path: String,
    start_line: usize,
    end_line: usize,
    added: usize,
    deleted: usize,
    hunks: Vec<(usize, String)>,
    sample_removed: Vec<String>,
    sample_added: Vec<String>,
}

fn parse_diff_file_path(header_line: &str) -> String {
    let rest = header_line
        .strip_prefix("diff --git ")
        .unwrap_or(header_line);
    if let Some((_, b_part)) = rest.rsplit_once(" b/") {
        b_part.trim().to_string()
    } else {
        rest.trim().to_string()
    }
}

fn condense_git_diff(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut files: Vec<DiffFileSummary> = Vec::new();
    let mut total_added = 0usize;
    let mut total_deleted = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        if line.starts_with("diff --git ") {
            files.push(DiffFileSummary {
                path: parse_diff_file_path(line),
                start_line: line_no,
                end_line: line_no,
                added: 0,
                deleted: 0,
                hunks: Vec::new(),
                sample_removed: Vec::new(),
                sample_added: Vec::new(),
            });
            continue;
        }
        let Some(cur) = files.last_mut() else {
            continue;
        };
        cur.end_line = line_no;
        if line.starts_with("@@ ") {
            let hunk_header = line.trim();
            cur.hunks.push((line_no, truncate_chars(hunk_header, 90)));
        } else if let Some(rest) = line.strip_prefix('+')
            && !line.starts_with("+++ ")
        {
            cur.added += 1;
            total_added += 1;
            if cur.sample_added.len() < MAX_PREVIEW_CHANGES_PER_SIDE && !rest.trim().is_empty() {
                cur.sample_added.push(format!(
                    "+{}",
                    truncate_chars(rest.trim(), MAX_DIFF_PREVIEW_LINE_CHARS)
                ));
            }
        } else if let Some(rest) = line.strip_prefix('-')
            && !line.starts_with("--- ")
        {
            cur.deleted += 1;
            total_deleted += 1;
            if cur.sample_removed.len() < MAX_PREVIEW_CHANGES_PER_SIDE && !rest.trim().is_empty() {
                cur.sample_removed.push(format!(
                    "-{}",
                    truncate_chars(rest.trim(), MAX_DIFF_PREVIEW_LINE_CHARS)
                ));
            }
        }
    }

    let mut out = Vec::new();
    out.push(format!(
        "[condensed:git_diff | raw={}B ({} lines) | files={} | +{total_added} -{total_deleted}]",
        raw.len(),
        lines.len(),
        files.len()
    ));
    for f in &files {
        out.push(format!(
            "file: {} (+{} -{}, raw L{}-L{}, {} hunks)",
            f.path,
            f.added,
            f.deleted,
            f.start_line,
            f.end_line,
            f.hunks.len()
        ));
        for (hln, htxt) in f.hunks.iter().take(MAX_HUNKS_PER_DIFF_FILE) {
            out.push(format!("  hunk L{hln}: {htxt}"));
        }
        if f.hunks.len() > MAX_HUNKS_PER_DIFF_FILE {
            out.push(format!(
                "  ... ({} more hunk(s))",
                f.hunks.len() - MAX_HUNKS_PER_DIFF_FILE
            ));
        }
        for s in &f.sample_removed {
            out.push(format!("  {s}"));
        }
        for s in &f.sample_added {
            out.push(format!("  {s}"));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_distinguishes_kinds_and_avoids_synthetic_false_positives() {
        let synthetic = format!(
            "exit_code=1\n[stderr]\nerror[E0308]: bad type\n{}",
            "F".repeat(700)
        );
        assert_eq!(
            detect_output_kind("run_command", &synthetic),
            OutputKind::Generic
        );
        assert!(condense_tool_output("run_command", &synthetic, 4096).is_none());

        assert_eq!(
            detect_output_kind("run_command", "Compiling foo v0.1.0\nFinished dev\n"),
            OutputKind::CargoBuildOrTest
        );
        assert_eq!(
            detect_output_kind(
                "run_command",
                "=== test session starts ===\ncollected 5 items\n"
            ),
            OutputKind::PythonTest
        );
        assert_eq!(
            detect_output_kind("run_command", "src/a.ts(10,2): error TS2322: bad\n"),
            OutputKind::TypeScriptOrJs
        );
        assert_eq!(
            detect_output_kind("git_diff", "diff --git a/a.rs b/a.rs\n@@ -1,2 +1,2 @@\n"),
            OutputKind::GitDiff
        );
    }

    #[test]
    fn cargo_test_condenses_over_65_percent_and_keeps_diagnostics() {
        let mut raw = String::from("exit_code=101\n[stderr]\n");
        for i in 0..80 {
            raw.push_str(&format!(
                "   Compiling dep_{i} v0.{i}.0 (/cargo/registry/src/dep_{i})\n"
            ));
        }
        raw.push_str("running 120 tests\n");
        for i in 0..119 {
            raw.push_str(&format!(
                "test suite::case_{i:03}_passes_cleanly_with_extra_detail ... ok\n"
            ));
        }
        raw.push_str("test suite::case_119_breaks ... FAILED\n\nfailures:\n\n");
        raw.push_str("---- suite::case_119_breaks stdout ----\n");
        raw.push_str("thread 'suite::case_119_breaks' panicked at crates/demo/src/lib.rs:42:9:\n");
        raw.push_str("assertion `left == right` failed\n  left: 10\n right: 20\n\n");
        raw.push_str("failures:\n    suite::case_119_breaks\n\n");
        raw.push_str(
            "test result: FAILED. 119 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );

        let out = condense_tool_output("run_command", &raw, 4096).expect("condensed");
        assert_eq!(out.kind, OutputKind::CargoBuildOrTest);
        assert!(
            out.compression_ratio_pct >= 65,
            "ratio={}%",
            out.compression_ratio_pct
        );
        assert!(out.condensed.contains("exit_code=101"));
        assert!(out.condensed.contains("crates/demo/src/lib.rs:42:9"));
        assert!(out.condensed.contains("suite::case_119_breaks"));
        assert!(out.condensed.contains("test result: FAILED"));
        assert!(!out.condensed.contains("case_000_passes_cleanly"));
    }

    #[test]
    fn python_pytest_condenses_over_65_percent_and_keeps_failure() {
        let mut raw = String::from("exit_code=1\n=== test session starts ===\n");
        raw.push_str("platform win32 -- Python 3.12.0, pytest-8.2.0\n");
        raw.push_str("rootdir: D:/repo\ncollecting ... collected 90 items\n\n");
        for i in 0..89 {
            raw.push_str(&format!(
                "tests/test_mod_{i}.py::test_ok_{i:03}_verified_behavior PASSED [{i}%]\n"
            ));
        }
        raw.push_str("tests/test_mod_fail.py::test_bad_total FAILED [100%]\n");
        raw.push_str("=== FAILURES ===\n___ test_bad_total ___\n");
        raw.push_str("tests/test_mod_fail.py:88: in test_bad_total\n");
        raw.push_str(">   assert total == 42\nE   AssertionError: assert 41 == 42\n");
        raw.push_str("=== short test summary info ===\n");
        raw.push_str(
            "FAILED tests/test_mod_fail.py::test_bad_total - AssertionError: assert 41 == 42\n",
        );
        raw.push_str("1 failed, 89 passed in 1.23s\n");

        let out = condense_tool_output("run_command", &raw, 4096).expect("condensed");
        assert_eq!(out.kind, OutputKind::PythonTest);
        assert!(
            out.compression_ratio_pct >= 65,
            "ratio={}%",
            out.compression_ratio_pct
        );
        assert!(out.condensed.contains("tests/test_mod_fail.py:88"));
        assert!(out.condensed.contains("AssertionError: assert 41 == 42"));
        assert!(out.condensed.contains("1 failed, 89 passed"));
    }

    #[test]
    fn ts_vitest_and_git_diff_condense_over_65_percent() {
        let mut ts_raw = String::from("exit_code=1\nRUN v2.1.0 /repo\n");
        for i in 0..90 {
            ts_raw.push_str(&format!(
                " ✓ src/comp_{i}.test.ts > renders variant {i} cleanly without warnings 12ms\n"
            ));
        }
        ts_raw.push_str(" FAIL src/checkout.test.ts > calculates tax\n");
        ts_raw.push_str("AssertionError: expected 108 to be 110\n");
        ts_raw.push_str(" at src/checkout.test.ts:55:12\n");
        ts_raw.push_str("Test Files 1 failed | 90 passed (91)\n");

        let ts_out = condense_tool_output("run_command", &ts_raw, 4096).expect("ts condensed");
        assert_eq!(ts_out.kind, OutputKind::TypeScriptOrJs);
        assert!(
            ts_out.compression_ratio_pct >= 65,
            "ratio={}%",
            ts_out.compression_ratio_pct
        );
        assert!(ts_out.condensed.contains("src/checkout.test.ts:55:12"));
        assert!(ts_out.condensed.contains("Test Files 1 failed"));

        let mut diff_raw = String::new();
        for f in 0..5 {
            diff_raw.push_str(&format!("diff --git a/src/file_{f}.rs b/src/file_{f}.rs\n"));
            diff_raw.push_str(&format!("--- a/src/file_{f}.rs\n+++ b/src/file_{f}.rs\n"));
            diff_raw.push_str("@@ -10,40 +10,40 @@ fn work()\n");
            for l in 0..35 {
                diff_raw.push_str(&format!(
                    " let unchanged_context_variable_{l} = compute_value({l});\n"
                ));
            }
            diff_raw.push_str("-let old_limit = 100;\n+let new_limit = 200;\n");
        }
        let diff_out = condense_tool_output("git_diff", &diff_raw, 4096).expect("diff condensed");
        assert_eq!(diff_out.kind, OutputKind::GitDiff);
        assert!(
            diff_out.compression_ratio_pct >= 65,
            "ratio={}%",
            diff_out.compression_ratio_pct
        );
        assert!(diff_out.condensed.contains("file: src/file_0.rs"));
        assert!(diff_out.condensed.contains("hunk L4: @@ -10,40 +10,40 @@"));
        assert!(diff_out.condensed.contains("+let new_limit = 200;"));
    }
}
