//! Zero-overhead deterministic pre-conclude verification gate (`end_turn` interceptor).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::doom_loop::RoundCallRecord;
use super::workspace_snapshot::SNAPSHOT_SKIP_DIRS;

const VERIFY_GATE_SCAN_DEPTH: usize = 2;
const VERIFY_GATE_MAX_LISTED: usize = 3;
const VERIFY_GATE_MIN_MAX_ROUNDS_FOR_UNPROMPTED_CHECK: usize = 15;

const SCRATCH_PREFIXES: &[&str] = &[
    "_tmp",
    "tmp_",
    "temp_",
    "_check",
    "check_tmp",
    "scratch_",
    "_test_tmp",
    "debug_tmp",
];
const SCRATCH_SUFFIXES: &[&str] = &[".bak", ".tmp"];

fn scan_shallow_files(ws_root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(ws_root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if ft.is_dir() {
                if depth < VERIFY_GATE_SCAN_DEPTH
                    && !SNAPSHOT_SKIP_DIRS
                        .iter()
                        .any(|skip| skip.eq_ignore_ascii_case(name_str))
                {
                    stack.push((entry.path(), depth + 1));
                }
            } else if ft.is_file()
                && let Ok(rel) = entry.path().strip_prefix(ws_root)
            {
                out.insert(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out
}

pub(super) fn is_scratch_filename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    SCRATCH_PREFIXES.iter().any(|p| lower.starts_with(p))
        || SCRATCH_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

fn format_path_sample(paths: &[String]) -> String {
    let shown: Vec<String> = paths
        .iter()
        .take(VERIFY_GATE_MAX_LISTED)
        .map(|p| format!("`{p}`"))
        .collect();
    if paths.len() > VERIFY_GATE_MAX_LISTED {
        format!(
            "{} (+{} more)",
            shown.join(", "),
            paths.len() - VERIFY_GATE_MAX_LISTED
        )
    } else {
        shown.join(", ")
    }
}

/// Tracks edits, verification commands, and scratch files for one `submit_turn`.
/// Fires at most once per turn, adding zero tokens/rounds when the workspace is clean.
#[derive(Debug, Default)]
pub(super) struct VerifyGateTracker {
    initial_files: BTreeSet<String>,
    had_any_mutation: bool,
    ever_ran_verify_tool: bool,
    unverified_mutated_paths: BTreeSet<String>,
    fired: bool,
}

impl VerifyGateTracker {
    pub(super) fn new(ws_root: &Path) -> Self {
        Self {
            initial_files: scan_shallow_files(ws_root),
            had_any_mutation: false,
            ever_ran_verify_tool: false,
            unverified_mutated_paths: BTreeSet::new(),
            fired: false,
        }
    }

    pub(super) fn observe_round(&mut self, records: &[RoundCallRecord]) {
        for c in records {
            if c.ok
                && matches!(
                    c.tool_name.as_str(),
                    "edit_file" | "write_file" | "multi_replace"
                )
            {
                self.had_any_mutation = true;
                let path = c
                    .edit_path
                    .clone()
                    .unwrap_or_else(|| "<edited file>".to_string());
                self.unverified_mutated_paths.insert(path);
            } else if matches!(c.tool_name.as_str(), "run_command" | "lsp_diagnostics") {
                self.ever_ran_verify_tool = true;
                if c.ok {
                    self.unverified_mutated_paths.clear();
                }
            }
        }
    }

    pub(super) fn has_fired(&self) -> bool {
        self.fired
    }

    pub(super) fn had_any_mutation(&self) -> bool {
        self.had_any_mutation
    }

    pub(super) fn check_before_conclude(
        &mut self,
        ws_root: &Path,
        user_prompt: &str,
        max_rounds: usize,
    ) -> Option<String> {
        if self.fired || !self.had_any_mutation {
            return None;
        }
        let current_files = scan_shallow_files(ws_root);
        let leftover_scratch: Vec<String> = current_files
            .difference(&self.initial_files)
            .filter(|rel| {
                let basename = rel.rsplit('/').next().unwrap_or(rel);
                is_scratch_filename(basename) && !user_prompt.contains(basename)
            })
            .cloned()
            .collect();

        let need_verify = !self.unverified_mutated_paths.is_empty()
            && (self.ever_ran_verify_tool
                || max_rounds >= VERIFY_GATE_MIN_MAX_ROUNDS_FOR_UNPROMPTED_CHECK);

        if leftover_scratch.is_empty() && !need_verify {
            return None;
        }

        self.fired = true;
        let mut items: Vec<String> = Vec::new();
        if need_verify {
            let paths: Vec<String> = self.unverified_mutated_paths.iter().cloned().collect();
            items.push(format!(
                "({}) you modified {} after your last passing check — run a concise verification command",
                items.len() + 1,
                format_path_sample(&paths)
            ));
        }
        if !leftover_scratch.is_empty() {
            items.push(format!(
                "({}) remove temporary scratch file(s) {} with `rm -f`",
                items.len() + 1,
                format_path_sample(&leftover_scratch)
            ));
        }
        Some(format!(
            "[Verify Gate] Before concluding: {}. Conclude immediately once verified.",
            items.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_pattern_matches_only_temp_artifacts() {
        for scratch in [
            "tmp_check.py",
            "_tmp.js",
            "temp_verify.py",
            "_check.py",
            "check_tmp.rs",
            "scratch_run.sh",
            "_test_tmp.py",
            "debug_tmp.log",
            "foo.py.bak",
            "data.tmp",
        ] {
            assert!(is_scratch_filename(scratch), "should flag {scratch}");
        }
        for keep in [
            "test_parser.py",
            "parser_test.rs",
            "app.test.js",
            "spec.spec.ts",
            "main.rs",
            "check_health.py",
            "template.py",
        ] {
            assert!(!is_scratch_filename(keep), "must not flag {keep}");
        }
    }

    #[test]
    fn gate_fires_at_most_once_even_when_ignored() {
        let ws = tempfile::tempdir().expect("ws");
        let mut gate = VerifyGateTracker::new(ws.path());
        std::fs::write(ws.path().join("tmp_probe.py"), "x=1\n").expect("scratch");
        gate.observe_round(&[RoundCallRecord {
            tool_name: "edit_file".to_string(),
            args_hash: "h".to_string(),
            ok: true,
            err_sig: None,
            edit_path: Some("app.rs".to_string()),
        }]);
        let first = gate.check_before_conclude(ws.path(), "fix app", 20);
        assert!(first.is_some_and(|m| m.contains("[Verify Gate]")));
        assert!(gate.has_fired());
        assert_eq!(gate.check_before_conclude(ws.path(), "fix app", 20), None);
    }
}
