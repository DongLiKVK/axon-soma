use super::*;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "soma_text_match_{prefix}_{}_{}_{}",
            std::process::id(),
            nanos,
            seq
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ---- 1. SimpleRegex tests ----

#[test]
fn regex_literals_dots_and_quantifiers() {
    let re = SimpleRegex::compile("ab+c?d*", false).unwrap();
    assert_eq!(re.find("xxabbbddyy"), Some((2, 8)));
    assert_eq!(re.find("abc"), Some((0, 3)));
    assert!(!re.is_match("ac"));

    let dot = SimpleRegex::compile("a.b", false).unwrap();
    assert!(dot.is_match("axb"));
    assert!(dot.is_match("a中b"));
    assert!(!dot.is_match("a\nb"));
}

#[test]
fn regex_anchors_and_multiline() {
    let re = SimpleRegex::compile("^bar$", false).unwrap();
    assert_eq!(re.find("foo\nbar\nbaz"), Some((4, 7)));
    assert!(!re.is_match("foobar"));
    assert!(!re.is_match("barbaz"));

    let empty_line = SimpleRegex::compile("^$", false).unwrap();
    assert_eq!(empty_line.find("a\n\nb"), Some((2, 2)));
    assert_eq!(empty_line.find(""), Some((0, 0)));
}

#[test]
fn regex_classes_shorthands_and_escapes() {
    let re = SimpleRegex::compile(r"^\w+\s+=\s+\d+(\.\d+)?$", false).unwrap();
    assert!(re.is_match("count_1 = 42.5"));
    assert!(re.is_match("x = 0"));
    assert!(!re.is_match("x = abc"));

    let neg = SimpleRegex::compile(r"[^0-9a-f]+", false).unwrap();
    assert_eq!(neg.find("12abXYZ34"), Some((4, 7)));

    let inverted_shorthand = SimpleRegex::compile(r"\D+\W+\S+", false).unwrap();
    assert!(inverted_shorthand.is_match("abc!@#xyz"));

    let escaped = SimpleRegex::compile(r"\(a\+b\)\*\[\d\]", false).unwrap();
    assert!(escaped.is_match("(a+b)*[7]"));
}

#[test]
fn regex_alternation_grouping_and_case_insensitive() {
    let re = SimpleRegex::compile("(cat|dog|鸟)+", true).unwrap();
    assert_eq!(re.find("my DOGCat鸟!"), Some((3, 12)));
    assert!(!re.is_match("fish"));

    let cls = SimpleRegex::compile("[a-f]+", true).unwrap();
    assert_eq!(cls.find("zzABcdEF99"), Some((2, 8)));

    let neg_cls = SimpleRegex::compile("[^a-c]+", true).unwrap();
    assert_eq!(neg_cls.find("aBcXYZabc"), Some((3, 6)));
}

#[test]
fn regex_utf8_byte_ranges() {
    let re = SimpleRegex::compile("你好.+世界", false).unwrap();
    let text = "前缀：你好，Rust 世界！";
    let (start, end) = re.find(text).expect("should match utf8");
    assert_eq!(&text[start..end], "你好，Rust 世界");
}

#[test]
fn regex_errors_on_invalid_syntax() {
    assert!(SimpleRegex::compile("(abc", false).is_err());
    assert!(SimpleRegex::compile("abc)", false).is_err());
    assert!(SimpleRegex::compile("[abc", false).is_err());
    assert!(SimpleRegex::compile("abc]", false).is_err());
    assert!(SimpleRegex::compile(r"abc\", false).is_err());
    assert!(SimpleRegex::compile(r"[a\", false).is_err());
    assert!(SimpleRegex::compile("[z-a]", false).is_err());
    assert!(SimpleRegex::compile("*abc", false).is_err());
}

#[test]
fn regex_redos_linear_time_safety() {
    let re = SimpleRegex::compile("(a+)+b", false).unwrap();
    let evil = "a".repeat(200);
    let start = Instant::now();
    assert!(!re.is_match(&evil));
    assert!(
        start.elapsed().as_millis() < 200,
        "Thompson NFA must finish in linear time without backtracking"
    );

    let evil_alt = SimpleRegex::compile("(a|aa)*b", false).unwrap();
    assert!(!evil_alt.is_match(&"a".repeat(150)));
}

// ---- 2. glob_matches tests ----

#[test]
fn glob_basic_wildcards_and_basename_fallback() {
    assert!(glob_matches("*.rs", "src/main.rs"));
    assert!(glob_matches("*.rs", "main.rs"));
    assert!(!glob_matches("*.rs", "src/main.ts"));
    assert!(glob_matches("file_?.txt", "dir/file_1.txt"));
    assert!(!glob_matches("file_?.txt", "dir/file_12.txt"));
    assert!(glob_matches("src\\*\\*.rs", "src/sub/mod.rs"));
}

#[test]
fn glob_double_star_and_brace_expansion() {
    assert!(glob_matches("**/*.rs", "main.rs"));
    assert!(glob_matches("**/*.rs", "a/b/c/main.rs"));
    assert!(glob_matches("src/**/mod.rs", "src/mod.rs"));
    assert!(glob_matches("src/**/mod.rs", "src/a/b/mod.rs"));
    assert!(!glob_matches("src/**/mod.rs", "tests/a/mod.rs"));

    assert!(glob_matches("*.{rs,toml,md}", "crates/soma/Cargo.toml"));
    assert!(glob_matches(
        "{src,tests}/**/*.{rs,txt}",
        "tests/unit/a.txt"
    ));
    assert!(!glob_matches("{src,tests}/**/*.{rs,txt}", "docs/a.txt"));
}

// ---- 3. GitIgnoreStack tests ----

#[test]
fn gitignore_always_ignores_git_and_handles_basic_rules() {
    let tmp = TempDirGuard::new("gitignore_basic");
    fs::write(
        tmp.path().join(".gitignore"),
        "# comment line\n\
         \\#literal_hash.txt\n\
         *.log\n\
         !important.log\n\
         build/\n\
         /root_only.txt\n\
         trailing_space   \n\
         escaped_space\\ \n",
    )
    .unwrap();

    let stack = GitIgnoreStack::load_for_root(tmp.path());

    // .git always ignored
    assert!(stack.is_ignored(".git", true));
    assert!(stack.is_ignored(".git/config", false));
    assert!(stack.is_ignored("sub/.git/HEAD", false));

    // Comments and escaped #
    assert!(!stack.is_ignored("# comment line", false));
    assert!(stack.is_ignored("#literal_hash.txt", false));

    // Negation
    assert!(stack.is_ignored("debug.log", false));
    assert!(stack.is_ignored("nested/debug.log", false));
    assert!(!stack.is_ignored("important.log", false));
    assert!(!stack.is_ignored("nested/important.log", false));

    // Directory-only rule
    assert!(stack.is_ignored("build", true));
    assert!(stack.is_ignored("build/output.o", false));
    assert!(!stack.is_ignored("build", false));

    // Root-anchored rule
    assert!(stack.is_ignored("root_only.txt", false));
    assert!(!stack.is_ignored("sub/root_only.txt", false));

    // Trailing whitespace vs escaped trailing space
    assert!(stack.is_ignored("trailing_space", false));
    assert!(!stack.is_ignored("trailing_space   ", false));
    assert!(stack.is_ignored("escaped_space ", false));
}

#[test]
fn gitignore_nested_override_and_negation() {
    let tmp = TempDirGuard::new("gitignore_nested");
    let sub = tmp.path().join("packages").join("app");
    fs::create_dir_all(&sub).unwrap();

    fs::write(tmp.path().join(".gitignore"), "*.tmp\ndist/\n").unwrap();
    fs::write(sub.join(".gitignore"), "!keep.tmp\nsecret.json\n").unwrap();

    let mut stack = GitIgnoreStack::load_for_root(tmp.path());
    stack.push_dir(tmp.path(), &sub);

    assert!(stack.is_ignored("root.tmp", false));
    assert!(stack.is_ignored("packages/app/drop.tmp", false));
    assert!(!stack.is_ignored("packages/app/keep.tmp", false));
    assert!(stack.is_ignored("packages/app/secret.json", false));
    assert!(!stack.is_ignored("other/secret.json", false));
}

// ---- 4. build_multi_hunk_unified_diff tests ----

#[test]
fn unified_diff_identical_returns_empty() {
    assert_eq!(
        build_multi_hunk_unified_diff("a.rs", "line1\nline2\n", "line1\nline2\n", 3),
        ""
    );
}

#[test]
fn unified_diff_multi_hunk_separated_and_merged() {
    let old_lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let mut new_lines = old_lines.clone();
    new_lines[1] = "line 2 modified".to_string();
    new_lines[18] = "line 19 modified".to_string();

    let old_text = old_lines.join("\n") + "\n";
    let new_text = new_lines.join("\n") + "\n";

    let diff = build_multi_hunk_unified_diff("src/demo.rs", &old_text, &new_text, 2);
    assert!(diff.starts_with("--- a/src/demo.rs\n+++ b/src/demo.rs\n"));
    assert_eq!(diff.matches("@@ ").count(), 2);
    assert!(diff.contains("@@ -1,4 +1,4 @@\n"));
    assert!(diff.contains("@@ -17,4 +17,4 @@\n"));
    assert!(diff.contains("-line 2\n+line 2 modified\n"));
    assert!(diff.contains("-line 19\n+line 19 modified\n"));

    // Overlapping context merges into a single hunk.
    let mut close_lines = old_lines;
    close_lines[1] = "line 2 modified".to_string();
    close_lines[4] = "line 5 modified".to_string();
    let close_text = close_lines.join("\n") + "\n";
    let merged = build_multi_hunk_unified_diff("src/demo.rs", &old_text, &close_text, 2);
    assert_eq!(merged.matches("@@ ").count(), 1);
}

#[test]
fn unified_diff_utf8_and_large_fallback() {
    let old_utf8 = "第一行\n旧内容\n第三行\n";
    let new_utf8 = "第一行\n新内容\n第三行\n";
    let diff = build_multi_hunk_unified_diff("文档.md", old_utf8, new_utf8, 1);
    assert!(diff.contains("--- a/文档.md\n+++ b/文档.md\n"));
    assert!(diff.contains("-旧内容\n+新内容\n"));

    // Large file exceeding MAX_LCS_CELLS (700 * 700 = 490_000 > 400_000)
    let mut large_old = String::from("header\n");
    let mut large_new = String::from("header\n");
    for i in 0..700 {
        let _ = writeln!(large_old, "old_{i}");
        let _ = writeln!(large_new, "new_{i}");
    }
    large_old.push_str("footer\n");
    large_new.push_str("footer\n");

    let large_diff = build_multi_hunk_unified_diff("big.txt", &large_old, &large_new, 1);
    assert_eq!(large_diff.matches("@@ ").count(), 1);
    assert!(large_diff.contains(" header\n"));
    assert!(large_diff.contains("-old_0\n"));
    assert!(large_diff.contains("+new_699\n"));
    assert!(large_diff.contains(" footer\n"));
}

// ---- 5. apply_multi_replace tests ----

#[test]
fn multi_replace_preserves_crlf_and_handles_line_hints() {
    let orig = "alpha = 1\r\nvalue = 10\r\nmid = 0\r\nvalue = 10\r\nomega = 9\r\n";
    let hunks = vec![
        ReplaceHunk {
            old_str: "value = 10".to_string(),
            new_str: "value = 20".to_string(),
            start_line: Some(2),
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        },
        ReplaceHunk {
            old_str: "value = 10".to_string(),
            new_str: "value = 30".to_string(),
            start_line: Some(4),
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        },
    ];
    let res = apply_multi_replace("cfg.ini", orig, &hunks).unwrap();
    assert_eq!(res.line_ending, LineEnding::CrLf);
    assert_eq!(res.applied_replacements, 2);
    assert_eq!(
        res.new_text,
        "alpha = 1\r\nvalue = 20\r\nmid = 0\r\nvalue = 30\r\nomega = 9\r\n"
    );
}

#[test]
fn multi_replace_reports_closest_snippet_on_miss() {
    let orig = "fn main() {\n    let count = 42;\n    println!(\"{count}\");\n}\n";
    let err = apply_multi_replace(
        "main.rs",
        orig,
        &[ReplaceHunk {
            old_str: "let count = 99;".to_string(),
            new_str: "let count = 100;".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap_err();
    assert!(err.contains("not found"));
    assert!(err.contains("L2:     let count = 42;"));
    assert!(err.contains("start_line=2, end_line=2"));
}

#[test]
fn multi_replace_exact_match_reports_zero_normalized_matches() {
    let orig = "fn main() {\n    let x = 1;\n}\n";
    let res = apply_multi_replace(
        "main.rs",
        orig,
        &[ReplaceHunk {
            old_str: "    let x = 1;".to_string(),
            new_str: "    let x = 2;".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap();
    assert_eq!(res.normalized_indent_matches, 0);
    assert_eq!(res.new_text, "fn main() {\n    let x = 2;\n}\n");
}

#[test]
fn multi_replace_heals_unique_indent_and_trailing_ws_and_reindents() {
    let orig = "fn run() {\n    if ready {   \n        step_a();\t\n    }\n}\n";
    let res = apply_multi_replace(
        "run.rs",
        orig,
        &[ReplaceHunk {
            old_str: "if ready {\n    step_a();\n}".to_string(),
            new_str: "if ready {\n    step_a();\n\n    step_b();\n}".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap();
    assert_eq!(res.normalized_indent_matches, 1);
    assert_eq!(
        res.new_text,
        "fn run() {\n    if ready {\n        step_a();\n\n        step_b();\n    }\n}\n"
    );
}

#[test]
fn multi_replace_rejects_multiple_normalized_candidates_and_broken_relative_indent() {
    let dup = "fn a() {\n    let k = 1;\n}\nfn b() {\n        let k = 1;\n}\n";
    let err = apply_multi_replace(
        "dup.rs",
        dup,
        &[ReplaceHunk {
            old_str: "          let k = 1;".to_string(),
            new_str: "          let k = 2;".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap_err();
    assert!(err.contains("matched 2 times after whitespace/indent normalization"));
    assert!(err.contains("L2:") && err.contains("L5:"));

    let nested = "fn a() {\n    if x {\n        y();\n    }\n}\n";
    let err_rel = apply_multi_replace(
        "nested.rs",
        nested,
        &[ReplaceHunk {
            old_str: "if x {\ny();\n}".to_string(),
            new_str: "if x {\nz();\n}".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap_err();
    assert!(err_rel.contains("not found"));
}

#[test]
fn multi_replace_miss_returns_plus_minus_five_line_window_and_hint() {
    let mut lines = Vec::new();
    for i in 1..=25 {
        if i == 12 {
            lines.push("    let special_timeout_ms = 4200;".to_string());
        } else {
            lines.push(format!("    let line_{i} = {i};"));
        }
    }
    let orig = format!("{}\n", lines.join("\n"));
    let err = apply_multi_replace(
        "cfg.rs",
        &orig,
        &[ReplaceHunk {
            old_str: "let special_timeout_ms = 9999;".to_string(),
            new_str: "let special_timeout_ms = 8000;".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap_err();
    assert!(err.contains("start_line=12, end_line=12"));
    assert!(err.contains("L7:") && err.contains("L12:") && err.contains("L17:"));
    assert!(!err.contains("L6:"));
    assert!(!err.contains("L18:"));
}

#[test]
fn multi_replace_exact_match_has_priority_over_trimmed_ws_variant() {
    let orig = "let flag = 1;   \nlet flag = 1;\n";
    let res = apply_multi_replace(
        "prio.rs",
        orig,
        &[ReplaceHunk {
            old_str: "let flag = 1;\n".to_string(),
            new_str: "let flag = 2;\n".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap();
    assert_eq!(res.normalized_indent_matches, 0);
    assert_eq!(res.new_text, "let flag = 1;   \nlet flag = 2;\n");
}

#[test]
fn multi_replace_recovers_unique_crlf_and_trailing_ws_preserving_crlf() {
    let orig = "fn f() {\r\n    let a = 1;   \r\n    let b = 2;\t \r\n}\r\n";
    let res = apply_multi_replace(
        "crlf.rs",
        orig,
        &[ReplaceHunk {
            old_str: "    let a = 1;\n    let b = 2;\n".to_string(),
            new_str: "    let a = 10;\n    let b = 20;\n".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap();
    assert_eq!(res.line_ending, LineEnding::CrLf);
    assert_eq!(res.normalized_indent_matches, 1);
    assert_eq!(
        res.new_text,
        "fn f() {\r\n    let a = 10;\r\n    let b = 20;\r\n}\r\n"
    );
}

#[test]
fn multi_replace_rejects_ambiguous_trimmed_ws_only_matches() {
    let orig = "    let same = 1;  \n    let same = 1;\t\n";
    let err = apply_multi_replace(
        "ambig_ws.rs",
        orig,
        &[ReplaceHunk {
            old_str: "    let same = 1;\n".to_string(),
            new_str: "    let same = 2;\n".to_string(),
            start_line: None,
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap_err();
    assert!(
        err.contains("matched 2 times after whitespace/indent normalization"),
        "err={err}"
    );
    assert!(err.contains("L1:") && err.contains("L2:"), "err={err}");
}

#[test]
fn multi_replace_atomic_rollback_and_unique_drifted_line_hint() {
    let orig = "alpha\nbeta   \ngamma\n";
    let err = apply_multi_replace(
        "atomic.txt",
        orig,
        &[
            ReplaceHunk {
                old_str: "beta".to_string(),
                new_str: "BETA".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            },
            ReplaceHunk {
                old_str: "missing".to_string(),
                new_str: "X".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            },
        ],
    )
    .unwrap_err();
    assert!(err.contains("hunk[1]"));

    let mut lines = Vec::new();
    for i in 1..=30 {
        lines.push(format!("line_{i:02} = {i}"));
    }
    let big = format!("{}\n", lines.join("\n"));
    let res_win = apply_multi_replace(
        "drift.txt",
        &big,
        &[ReplaceHunk {
            old_str: "line_10 = 10".to_string(),
            new_str: "line_10 = TEN".to_string(),
            start_line: Some(12),
            end_line: Some(15),
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap();
    assert!(res_win.new_text.contains("line_10 = TEN"));

    let res_hint = apply_multi_replace(
        "drift.txt",
        &big,
        &[ReplaceHunk {
            old_str: "line_05 = 5".to_string(),
            new_str: "line_05 = FIVE".to_string(),
            start_line: Some(16),
            end_line: None,
            expected_occurrences: None,
            replace_all: false,
        }],
    )
    .unwrap();
    assert!(res_hint.new_text.contains("line_05 = FIVE"));
}

// ---- 6. extract_symbols tests ----

#[test]
fn symbol_extractor_handles_rust_python_and_ts() {
    let rs = r##"
// fn fake_comment() {}
pub struct Engine<'a> {
name: &'a str,
}
impl<'a> Engine<'a> {
pub unsafe async fn run(&self) -> usize {
    let s = r#"fn fake_raw() {}"#;
    let brace = '{';
    s.len() + usize::from(brace == '{')
}
}
"##;
    let rs_syms = extract_symbols("engine.rs", rs);
    assert!(
        rs_syms
            .iter()
            .any(|s| s.name == "Engine" && s.kind == SymbolKind::Struct)
    );
    assert!(rs_syms.iter().any(|s| s.name == "run"
        && s.kind == SymbolKind::Method
        && s.container.as_deref() == Some("Engine")));
    assert!(!rs_syms.iter().any(|s| s.name.contains("fake_")));

    let py = "class Worker:\n    \"\"\"\n    def fake_doc():\n        pass\n    \"\"\"\n    async def start(self):\n        return 1\n\ndef helper():\n    return 2\n";
    let py_syms = extract_symbols("worker.py", py);
    assert!(py_syms.iter().any(|s| s.name == "Worker"
        && s.kind == SymbolKind::Class
        && s.start_line == 1
        && s.end_line == 7));
    assert!(py_syms.iter().any(|s| s.name == "start"
        && s.kind == SymbolKind::Method
        && s.container.as_deref() == Some("Worker")));
    assert!(py_syms.iter().any(|s| s.name == "helper"
        && s.kind == SymbolKind::Function
        && s.start_line == 9
        && s.end_line == 10));
    assert!(!py_syms.iter().any(|s| s.name == "fake_doc"));

    let ts = "export interface Config {\n  host: string;\n}\nexport type Id = string;\nexport class Client {\n  async fetch(url: string) {\n    const t = `hello {world}`;\n    return t;\n  }\n}\nexport const DEFAULT_PORT = 8080;\n";
    let ts_syms = extract_symbols("client.ts", ts);
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "Config" && s.kind == SymbolKind::Interface)
    );
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "Id" && s.kind == SymbolKind::TypeAlias)
    );
    assert!(ts_syms.iter().any(|s| s.name == "Client"
        && s.kind == SymbolKind::Class
        && s.start_line == 5
        && s.end_line == 10));
    assert!(ts_syms.iter().any(|s| s.name == "fetch"
        && s.kind == SymbolKind::Method
        && s.container.as_deref() == Some("Client")));
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "DEFAULT_PORT" && s.kind == SymbolKind::Export)
    );
}

// ---- 7. score_search_match tests ----

#[test]
fn score_search_match_prioritizes_definitions() {
    assert_eq!(
        score_search_match("src/lib.rs", "// target_sym comment", "target_sym", None),
        0
    );
    assert_eq!(
        score_search_match("src/lib.rs", "let x = target_sym();", "target_sym", None),
        1
    );
    assert_eq!(
        score_search_match(
            "src/lib.rs",
            "pub fn other(x: target_sym) {",
            "target_sym",
            None
        ),
        2
    );
    assert_eq!(
        score_search_match("src/lib.rs", "pub fn target_sym() {", "target_sym", None),
        3
    );
}
