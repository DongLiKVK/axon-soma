#![forbid(unsafe_code)]

use std::fs;

use axon_ops_adapter::{PermissionMode, ResultStore, WorkspacePermissionRules};
use axon_protocol::{ExecDecision, ToolAccessMode, ToolCallRequest, sha256_hex};
use serde_json::{Value, json};
use soma_core::{
    LineEnding, LocalWorkspaceOps, SymbolKind, SymbolLanguage, ToolExecutionOutput,
    extract_symbols, format_symbol_outline,
};
use tempfile::tempdir;

fn make_call(id: &str, tool: &str, args: Value, mode: ToolAccessMode) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.to_string(),
        tool_name: tool.to_string(),
        arguments: args,
        access_mode: mode,
        timeout_ms: None,
    }
}

fn run_read(ops: &LocalWorkspaceOps, id: &str, tool: &str, args: Value) -> ToolExecutionOutput {
    ops.execute_single_approved(
        &make_call(id, tool, args, ToolAccessMode::ReadOnly),
        64 * 1024,
    )
    .expect("execute read tool")
}

fn run_mut(ops: &LocalWorkspaceOps, id: &str, tool: &str, args: Value) -> ToolExecutionOutput {
    ops.execute_single_approved(
        &make_call(id, tool, args, ToolAccessMode::Mutating),
        64 * 1024,
    )
    .expect("execute mutating tool")
}

#[test]
fn t01_multi_replace_single_file_multi_hunk_diff() {
    let ws = tempdir().expect("tempdir");
    let lines: Vec<String> = (1..=30).map(|i| format!("let v_{i:02} = {i};")).collect();
    let file_path = ws.path().join("src.rs");
    fs::write(&file_path, format!("{}\n", lines.join("\n"))).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-1",
        "multi_replace",
        json!({
            "path": "src.rs",
            "edits": [
                { "old_str": "let v_02 = 2;", "new_str": "let v_02 = 200;" },
                { "old_str": "let v_28 = 28;", "new_str": "let v_28 = 2800;" }
            ]
        }),
    );

    assert!(out.ok, "multi_replace failed: {:?}", out.error);
    let diff = out.unified_diff.as_deref().unwrap_or("");
    assert_eq!(diff.matches("@@ ").count(), 2, "expected 2 hunks:\n{diff}");
    assert!(diff.contains("-let v_02 = 2;\n+let v_02 = 200;"));
    assert!(diff.contains("-let v_28 = 28;\n+let v_28 = 2800;"));
    let updated = fs::read_to_string(&file_path).expect("read");
    assert!(updated.contains("let v_02 = 200;"));
    assert!(updated.contains("let v_28 = 2800;"));
}

#[test]
fn t02_multi_replace_expected_occurrences_exact_match() {
    let ws = tempdir().expect("tempdir");
    let file_path = ws.path().join("cfg.rs");
    fs::write(
        &file_path,
        "const A: &str = \"OLD\";\nconst B: &str = \"OLD\";\nconst C: &str = \"OLD\";\n",
    )
    .expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-exp-ok",
        "multi_replace",
        json!({
            "path": "cfg.rs",
            "edits": [
                {
                    "old_str": "\"OLD\"",
                    "new_str": "\"NEW\"",
                    "expected_occurrences": 3
                }
            ]
        }),
    );

    assert!(out.ok, "expected exact count match: {:?}", out.error);
    let updated = fs::read_to_string(&file_path).expect("read");
    assert_eq!(updated.matches("\"NEW\"").count(), 3);
    assert!(!updated.contains("\"OLD\""));
}

#[test]
fn t03_multi_replace_expected_occurrences_mismatch_zero_write() {
    let ws = tempdir().expect("tempdir");
    let orig = "header = 1\ntoken = X\nmid = 2\ntoken = X\nfooter = 3\n";
    let file_path = ws.path().join("cfg.toml");
    fs::write(&file_path, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-exp-bad",
        "multi_replace",
        json!({
            "path": "cfg.toml",
            "edits": [
                { "old_str": "header = 1", "new_str": "header = 9" },
                { "old_str": "token = X", "new_str": "token = Y", "expected_occurrences": 3 }
            ]
        }),
    );

    assert!(!out.ok);
    let err = out.error.unwrap_or_default();
    assert!(err.contains("expected 3"), "unexpected err: {err}");
    assert!(err.contains("found 2"), "unexpected err: {err}");
    assert!(
        err.contains("L2:") && err.contains("L4:"),
        "missing lines: {err}"
    );
    assert_eq!(fs::read_to_string(&file_path).expect("read"), orig);
}

#[test]
fn t04_multi_replace_ambiguous_hunk_rejected_atomically() {
    let ws = tempdir().expect("tempdir");
    let orig = "first = 1\ndup = true\nsecond = 2\ndup = true\n";
    let file_path = ws.path().join("a.cfg");
    fs::write(&file_path, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-ambig",
        "multi_replace",
        json!({
            "path": "a.cfg",
            "edits": [
                { "old_str": "first = 1", "new_str": "first = 99" },
                { "old_str": "dup = true", "new_str": "dup = false" }
            ]
        }),
    );

    assert!(!out.ok);
    let err = out.error.unwrap_or_default();
    assert!(err.contains("matched 2 times"), "unexpected err: {err}");
    assert!(
        err.contains("L2:") && err.contains("L4:"),
        "missing line hints: {err}"
    );
    assert_eq!(fs::read_to_string(&file_path).expect("read"), orig);
}

#[test]
fn t05_multi_replace_missing_hunk_returns_closest_snippet() {
    let ws = tempdir().expect("tempdir");
    let orig = "fn boot() {\n    let timeout_ms = 5000;\n    let retries = 3;\n}\n";
    let file_path = ws.path().join("boot.rs");
    fs::write(&file_path, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-miss",
        "multi_replace",
        json!({
            "path": "boot.rs",
            "edits": [
                { "old_str": "let retries = 3;", "new_str": "let retries = 5;" },
                { "old_str": "let timeout_ms = 9000;", "new_str": "let timeout_ms = 10000;" }
            ]
        }),
    );

    assert!(!out.ok);
    let err = out.error.unwrap_or_default();
    assert!(err.contains("not found"), "unexpected err: {err}");
    assert!(
        err.contains("L2:     let timeout_ms = 5000;"),
        "expected closest snippet with L2, got:\n{err}"
    );
    assert_eq!(fs::read_to_string(&file_path).expect("read"), orig);
}

#[test]
fn t06_multi_replace_line_hint_disambiguates_duplicates() {
    let ws = tempdir().expect("tempdir");
    let mut rows = Vec::new();
    for i in 1..=25 {
        if i == 3 || i == 20 {
            rows.push("enabled = false".to_string());
        } else {
            rows.push(format!("field_{i} = {i}"));
        }
    }
    let file_path = ws.path().join("flags.toml");
    fs::write(&file_path, format!("{}\n", rows.join("\n"))).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-hint",
        "multi_replace",
        json!({
            "path": "flags.toml",
            "edits": [
                {
                    "old_str": "enabled = false",
                    "new_str": "enabled = true",
                    "line_hint": 20
                }
            ]
        }),
    );

    assert!(out.ok, "line_hint should disambiguate: {:?}", out.error);
    let updated = fs::read_to_string(&file_path).expect("read");
    let lines: Vec<&str> = updated.lines().collect();
    assert_eq!(lines[2], "enabled = false");
    assert_eq!(lines[19], "enabled = true");
}

#[test]
fn t07_multi_replace_window_anchor_accept_and_reject() {
    let ws = tempdir().expect("tempdir");
    let orig = "L1\nval = 1\nL3\nL4\nL5\nval = 1\nL7\n";
    let file_path = ws.path().join("win.txt");
    fs::write(&file_path, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // Out of window fails with hint pointing to actual occurrences.
    let bad = run_mut(
        &ops,
        "mr-win-bad",
        "multi_replace",
        json!({
            "path": "win.txt",
            "edits": [
                { "old_str": "val = 1", "new_str": "val = 2", "start_line": 3, "end_line": 5 }
            ]
        }),
    );
    assert!(!bad.ok);
    let err = bad.error.unwrap_or_default();
    assert!(err.contains("L3..=L5"), "err: {err}");
    assert!(err.contains("L2:") && err.contains("L6:"), "err: {err}");
    assert_eq!(fs::read_to_string(&file_path).expect("read"), orig);

    // Inside window succeeds and leaves line 2 untouched.
    let ok = run_mut(
        &ops,
        "mr-win-ok",
        "multi_replace",
        json!({
            "path": "win.txt",
            "edits": [
                { "old_str": "val = 1", "new_str": "val = 2", "start_line": 5, "end_line": 7 }
            ]
        }),
    );
    assert!(ok.ok, "in-window failed: {:?}", ok.error);
    let updated = fs::read_to_string(&file_path).expect("read");
    assert_eq!(updated, "L1\nval = 1\nL3\nL4\nL5\nval = 2\nL7\n");
}

#[test]
fn t08_multi_replace_overlapping_hunks_rejected_zero_write() {
    let ws = tempdir().expect("tempdir");
    let orig = "alpha\nbeta\ngamma\ndelta\n";
    let file_path = ws.path().join("ov.txt");
    fs::write(&file_path, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-ov",
        "multi_replace",
        json!({
            "path": "ov.txt",
            "edits": [
                { "old_str": "alpha\nbeta", "new_str": "ONE" },
                { "old_str": "beta\ngamma", "new_str": "TWO" }
            ]
        }),
    );

    assert!(!out.ok);
    let err = out.error.unwrap_or_default();
    assert!(err.contains("overlapping"), "err: {err}");
    assert_eq!(fs::read_to_string(&file_path).expect("read"), orig);
}

#[test]
fn t09_multi_replace_preserves_crlf_with_lf_inputs() {
    let ws = tempdir().expect("tempdir");
    let orig = "host = \"localhost\"\r\nport = 8080\r\ntls = false\r\n";
    let file_path = ws.path().join("win.ini");
    fs::write(&file_path, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-crlf",
        "multi_replace",
        json!({
            "path": "win.ini",
            "edits": [
                {
                    "old_str": "port = 8080\ntls = false",
                    "new_str": "port = 8443\ntls = true"
                }
            ]
        }),
    );

    assert!(out.ok, "crlf edit failed: {:?}", out.error);
    let updated = fs::read_to_string(&file_path).expect("read");
    assert_eq!(
        updated,
        "host = \"localhost\"\r\nport = 8443\r\ntls = true\r\n"
    );
    assert_eq!(soma_core::detect_line_ending(&updated), LineEnding::CrLf);
}

#[test]
fn t10_multi_replace_preserves_lf_with_crlf_inputs() {
    let ws = tempdir().expect("tempdir");
    let orig = "a = 1\nb = 2\nc = 3\n";
    let file_path = ws.path().join("unix.ini");
    fs::write(&file_path, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-lf",
        "multi_replace",
        json!({
            "path": "unix.ini",
            "edits": [
                {
                    "old_str": "a = 1\r\nb = 2",
                    "new_str": "a = 10\r\nb = 20"
                }
            ]
        }),
    );

    assert!(out.ok, "lf edit failed: {:?}", out.error);
    let updated = fs::read_to_string(&file_path).expect("read");
    assert_eq!(updated, "a = 10\nb = 20\nc = 3\n");
    assert!(!updated.contains("\r\n"));
}

#[test]
fn t11_multi_replace_multi_file_atomic_commit_and_rollback() {
    let ws = tempdir().expect("tempdir");
    let f1 = ws.path().join("one.rs");
    let f2 = ws.path().join("two.rs");
    fs::write(&f1, "pub const VER: u32 = 1;\n").expect("write");
    fs::write(&f2, "pub const NAME: &str = \"v1\";\n").expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // Second file fails -> first file MUST stay untouched.
    let fail = run_mut(
        &ops,
        "mr-mf-fail",
        "multi_replace",
        json!({
            "files": [
                { "path": "one.rs", "edits": [{ "old_str": "VER: u32 = 1", "new_str": "VER: u32 = 2" }] },
                { "path": "two.rs", "edits": [{ "old_str": "MISSING_TOKEN", "new_str": "v2" }] }
            ]
        }),
    );
    assert!(!fail.ok);
    assert_eq!(
        fs::read_to_string(&f1).expect("read"),
        "pub const VER: u32 = 1;\n"
    );
    assert_eq!(
        fs::read_to_string(&f2).expect("read"),
        "pub const NAME: &str = \"v1\";\n"
    );

    // Both valid -> both updated together with combined diff.
    let ok = run_mut(
        &ops,
        "mr-mf-ok",
        "multi_replace",
        json!({
            "files": [
                { "path": "one.rs", "edits": [{ "old_str": "VER: u32 = 1", "new_str": "VER: u32 = 2" }] },
                { "path": "two.rs", "edits": [{ "old_str": "\"v1\"", "new_str": "\"v2\"" }] }
            ]
        }),
    );
    assert!(ok.ok, "multi-file failed: {:?}", ok.error);
    let diff = ok.unified_diff.as_deref().unwrap_or("");
    assert!(diff.contains("--- a/one.rs"));
    assert!(diff.contains("--- a/two.rs"));
    assert_eq!(
        fs::read_to_string(&f1).expect("read"),
        "pub const VER: u32 = 2;\n"
    );
    assert_eq!(
        fs::read_to_string(&f2).expect("read"),
        "pub const NAME: &str = \"v2\";\n"
    );
}

#[test]
fn t12_multi_replace_preview_and_policy_gates() {
    let ws = tempdir().expect("tempdir");
    fs::create_dir_all(ws.path().join("secret")).expect("mkdir");
    fs::write(ws.path().join("app.rs"), "fn old() {}\n").expect("write");
    fs::write(ws.path().join("secret/key.txt"), "TOKEN=abc\n").expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // Preview does not mutate disk.
    let preview_call = make_call(
        "mr-prev",
        "multi_replace",
        json!({
            "path": "app.rs",
            "edits": [{ "old_str": "fn old()", "new_str": "fn new()" }]
        }),
        ToolAccessMode::Mutating,
    );
    let preview = ops
        .preview_call(&preview_call)
        .expect("preview")
        .expect("some");
    assert!(preview.contains("-fn old() {}\n+fn new() {}"));
    assert_eq!(
        fs::read_to_string(ws.path().join("app.rs")).expect("read"),
        "fn old() {}\n"
    );

    // PlanOnly denies multi_replace.
    assert!(matches!(
        ops.evaluate_with_mode(&preview_call, PermissionMode::PlanOnly),
        ExecDecision::Deny { .. }
    ));

    // AutoEdit allows safe multi_replace.
    assert!(matches!(
        ops.evaluate_with_mode(&preview_call, PermissionMode::AutoEdit),
        ExecDecision::Allow { .. }
    ));

    // deny_write_globs blocks multi_replace even if only the second file matches!
    ops.apply_workspace_rules(WorkspacePermissionRules {
        deny_write_globs: vec!["secret/**".to_string()],
        ..WorkspacePermissionRules::default()
    });
    let mixed_call = make_call(
        "mr-deny",
        "multi_replace",
        json!({
            "files": [
                { "path": "app.rs", "edits": [{ "old_str": "fn old()", "new_str": "fn new()" }] },
                { "path": "secret/key.txt", "edits": [{ "old_str": "abc", "new_str": "xyz" }] }
            ]
        }),
        ToolAccessMode::Mutating,
    );
    assert!(matches!(
        ops.evaluate_with_mode(&mixed_call, PermissionMode::AutoEdit),
        ExecDecision::Deny { .. }
    ));

    // allow_write_globs only allows when ALL files match.
    ops.apply_workspace_rules(WorkspacePermissionRules {
        allow_write_globs: vec!["app.rs".to_string()],
        ..WorkspacePermissionRules::default()
    });
    let partial_allow = make_call(
        "mr-partial",
        "multi_replace",
        json!({
            "files": [
                { "path": "app.rs", "edits": [{ "old_str": "fn old()", "new_str": "fn new()" }] },
                { "path": "secret/key.txt", "edits": [{ "old_str": "abc", "new_str": "xyz" }] }
            ]
        }),
        ToolAccessMode::Mutating,
    );
    assert!(matches!(
        ops.evaluate_with_mode(&partial_allow, PermissionMode::SafeAuto),
        ExecDecision::PromptUser { .. }
    ));
}

#[test]
fn t13_edit_file_upgraded_crlf_expected_and_closest_snippet() {
    let ws = tempdir().expect("tempdir");
    let p = ws.path().join("lib.rs");
    fs::write(&p, "pub fn a() {}\r\npub fn b() { 1 }\r\npub fn c() {}\r\n").expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // Wrong expected_occurrences fails without writing.
    let bad = run_mut(
        &ops,
        "ef-bad",
        "edit_file",
        json!({
            "path": "lib.rs",
            "old_str": "pub fn ",
            "new_str": "fn ",
            "expected_occurrences": 2
        }),
    );
    assert!(!bad.ok);
    assert!(bad.error.unwrap_or_default().contains("found 3"));

    // Closest snippet on miss.
    let miss = run_mut(
        &ops,
        "ef-miss",
        "edit_file",
        json!({
            "path": "lib.rs",
            "old_str": "pub fn b() { 999 }",
            "new_str": "pub fn b() { 2 }"
        }),
    );
    assert!(!miss.ok);
    assert!(
        miss.error
            .unwrap_or_default()
            .contains("L2: pub fn b() { 1 }")
    );

    // Line-hinted single edit preserves CRLF.
    let ok = run_mut(
        &ops,
        "ef-ok",
        "edit_file",
        json!({
            "path": "lib.rs",
            "old_str": "pub fn b() { 1 }",
            "new_str": "pub fn b() { 2 }",
            "start_line": 2
        }),
    );
    assert!(ok.ok, "edit_file failed: {:?}", ok.error);
    let updated = fs::read_to_string(&p).expect("read");
    assert_eq!(
        updated,
        "pub fn a() {}\r\npub fn b() { 2 }\r\npub fn c() {}\r\n"
    );
}

#[test]
fn t14_rust_symbol_extraction_comprehensive() {
    let code = r##"
// fn ignored_line_comment() {}
/*
   struct IgnoredBlockComment;
   /* nested comment enum IgnoredNested {} */
*/
pub mod sub;

pub struct Server<'a> {
    host: &'a str,
}

pub enum State {
    Idle,
    Running,
}

pub trait Runner {
    fn start(&mut self);
}

impl<'a> Runner for Server<'a> {
    fn start(&mut self) {
        let _s = "fn ignored_in_str() {}";
        let _r = r#"struct IgnoredRaw;"#;
        let _c = '{';
        let _d = '}';
    }
}

pub unsafe async fn bootstrap(
    port: u16,
) -> usize {
    usize::from(port)
}
"##;
    let syms = extract_symbols("src/server.rs", code);
    let has = |name: &str, kind: SymbolKind, container: Option<&str>| {
        syms.iter().any(|s| {
            s.name == name
                && s.kind == kind
                && s.language == SymbolLanguage::Rust
                && s.container.as_deref() == container
        })
    };

    assert!(has("sub", SymbolKind::Module, None));
    assert!(has("Server", SymbolKind::Struct, None));
    assert!(has("State", SymbolKind::Enum, None));
    assert!(has("Runner", SymbolKind::Trait, None));
    assert!(has("Runner for Server", SymbolKind::Impl, None));
    assert!(has("start", SymbolKind::Method, Some("Runner")));
    assert!(has("start", SymbolKind::Method, Some("Runner for Server")));
    assert!(has("bootstrap", SymbolKind::Function, None));
    assert!(
        !syms
            .iter()
            .any(|s| s.name.contains("ignored") || s.name.contains("Ignored"))
    );

    let bootstrap = syms
        .iter()
        .find(|s| s.name == "bootstrap")
        .expect("bootstrap");
    assert_eq!(bootstrap.start_line, 31);
    assert_eq!(bootstrap.end_line, 35);
}

#[test]
fn t15_python_symbol_extraction_and_docstrings() {
    let code = r#"
class Service:
    """Service docs.
    def fake_in_docstring():
        pass
    """

    def __init__(self, name):
        self.name = name

    async def handle(self, req):
        return req

def top_level(x):
    return x + 1
"#;
    let syms = extract_symbols("app/service.py", code);
    assert!(syms.iter().any(|s| s.name == "Service"
        && s.kind == SymbolKind::Class
        && s.start_line == 2
        && s.end_line == 12));
    assert!(syms.iter().any(|s| s.name == "__init__"
        && s.kind == SymbolKind::Method
        && s.container.as_deref() == Some("Service")));
    assert!(syms.iter().any(|s| s.name == "handle"
        && s.kind == SymbolKind::Method
        && s.container.as_deref() == Some("Service")
        && s.start_line == 11
        && s.end_line == 12));
    assert!(syms.iter().any(|s| s.name == "top_level"
        && s.kind == SymbolKind::Function
        && s.start_line == 14
        && s.end_line == 15));
    assert!(!syms.iter().any(|s| s.name == "fake_in_docstring"));
}

#[test]
fn t16_ts_js_symbol_extraction_and_templates() {
    let ts = r#"
export interface ApiResponse<T> {
  data: T;
}

export type RequestId = string;

export class ApiClient {
  private base: string;
  constructor(base: string) {
    this.base = base;
  }
  async fetchJson(path: string) {
    const msg = `GET {unbalanced ${path}`;
    return msg;
  }
}

export async function createClient(base: string) {
  return new ApiClient(base);
}

export const VERSION = "1.0.0";
"#;
    let ts_syms = extract_symbols("web/client.ts", ts);
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "ApiResponse" && s.kind == SymbolKind::Interface)
    );
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "RequestId" && s.kind == SymbolKind::TypeAlias)
    );
    assert!(ts_syms.iter().any(|s| s.name == "ApiClient"
        && s.kind == SymbolKind::Class
        && s.start_line == 8
        && s.end_line == 17));
    assert!(ts_syms.iter().any(|s| s.name == "fetchJson"
        && s.kind == SymbolKind::Method
        && s.container.as_deref() == Some("ApiClient")));
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "createClient" && s.kind == SymbolKind::Function)
    );
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "VERSION" && s.kind == SymbolKind::Export)
    );

    let js = "export function greet(name) {\n  return `hi {${name}}`;\n}\nexport class Greeter {\n  say() { return 'ok'; }\n}\n";
    let js_syms = extract_symbols("web/greet.mjs", js);
    assert!(js_syms.iter().any(|s| s.name == "greet"
        && s.kind == SymbolKind::Function
        && s.language == SymbolLanguage::JavaScript));
    assert!(
        js_syms
            .iter()
            .any(|s| s.name == "Greeter" && s.kind == SymbolKind::Class)
    );
    assert!(js_syms.iter().any(|s| s.name == "say"
        && s.kind == SymbolKind::Method
        && s.container.as_deref() == Some("Greeter")));

    let outline = format_symbol_outline("web/greet.mjs", &js_syms);
    assert!(outline.contains("greet") && outline.contains("L1..L3"));
}

#[test]
fn t17_list_symbols_chained_with_precise_read_file() {
    let ws = tempdir().expect("tempdir");
    fs::create_dir_all(ws.path().join("src")).expect("mkdir");
    fs::write(
        ws.path().join("src/math.rs"),
        "pub fn alpha() -> usize {\n    1\n}\n\npub fn target_fn(x: usize) -> usize {\n    x * 2\n}\n\npub struct Boxed {\n    val: usize,\n}\n",
    )
    .expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // Filter by query + kind.
    let listed = run_read(
        &ops,
        "ls-1",
        "list_symbols",
        json!({
            "path": "src/math.rs",
            "query": "target",
            "kind": "fn"
        }),
    );
    assert!(listed.ok, "list_symbols failed: {:?}", listed.error);
    assert!(listed.output_preview.contains("target_fn"));
    assert!(listed.output_preview.contains("L5..L7"));
    assert!(!listed.output_preview.contains("alpha"));

    // Read by symbol directly.
    let read_sym = run_read(
        &ops,
        "rd-sym",
        "read_file",
        json!({ "path": "src/math.rs", "symbol": "target_fn" }),
    );
    assert!(read_sym.ok, "read_file symbol failed: {:?}", read_sym.error);
    assert!(
        read_sym
            .output_preview
            .contains("// src/math.rs (lines 5..=7 of 11)")
    );
    assert!(read_sym.output_preview.contains("L5: pub fn target_fn"));
    assert!(!read_sym.output_preview.contains("L1:"));

    // Missing symbol gives available symbols hint.
    let missing = run_read(
        &ops,
        "rd-sym-miss",
        "read_file",
        json!({ "path": "src/math.rs", "symbol": "does_not_exist" }),
    );
    assert!(!missing.ok);
    let err = missing.error.unwrap_or_default();
    assert!(err.contains("available symbols") && err.contains("target_fn"));
}

#[test]
fn t18_search_text_weights_definitions_above_references_and_comments() {
    let ws = tempdir().expect("tempdir");
    fs::create_dir_all(ws.path().join("src")).expect("mkdir");
    fs::write(
        ws.path().join("src/a_comment.rs"),
        "// mentions special_compute in comment\nlet _x = special_compute();\n",
    )
    .expect("write");
    fs::write(
        ws.path().join("src/z_def.rs"),
        "pub fn special_compute() -> usize { 42 }\n",
    )
    .expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_read(
        &ops,
        "srch-def",
        "search_text",
        json!({ "query": "special_compute" }),
    );
    assert!(out.ok, "search failed: {:?}", out.error);
    let lines: Vec<&str> = out.output_preview.lines().collect();
    assert_eq!(lines.len(), 3, "got:\n{}", out.output_preview);
    assert!(
        lines[0].starts_with("src/z_def.rs:1:"),
        "def should be first: {:?}",
        lines
    );
    assert!(
        lines[1].starts_with("src/a_comment.rs:2:"),
        "usage second: {:?}",
        lines
    );
    assert!(
        lines[2].starts_with("src/a_comment.rs:1:"),
        "comment last: {:?}",
        lines
    );
}

#[test]
fn t19_search_text_nested_gitignore_stack_and_sibling_isolation() {
    let ws = tempdir().expect("tempdir");
    fs::create_dir_all(ws.path().join("pkg_a")).expect("mkdir");
    fs::create_dir_all(ws.path().join("pkg_b")).expect("mkdir");
    fs::write(ws.path().join(".gitignore"), "*.log\n").expect("write");
    fs::write(
        ws.path().join("pkg_a/.gitignore"),
        "!keep.log\nlocal_only.txt\n",
    )
    .expect("write");

    fs::write(ws.path().join("root.log"), "NEEDLE root\n").expect("write");
    fs::write(ws.path().join("pkg_a/keep.log"), "NEEDLE keep\n").expect("write");
    fs::write(ws.path().join("pkg_a/drop.log"), "NEEDLE drop\n").expect("write");
    fs::write(ws.path().join("pkg_a/local_only.txt"), "NEEDLE local_a\n").expect("write");
    // Sibling pkg_b must NOT inherit pkg_a/.gitignore!
    fs::write(ws.path().join("pkg_b/local_only.txt"), "NEEDLE local_b\n").expect("write");
    fs::write(ws.path().join("pkg_b/keep.log"), "NEEDLE b_log\n").expect("write");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_read(&ops, "srch-ig", "search_text", json!({ "query": "NEEDLE" }));
    assert!(out.ok, "search failed: {:?}", out.error);
    let txt = &out.output_preview;
    assert!(
        txt.contains("pkg_a/keep.log"),
        "negated rule should keep file:\n{txt}"
    );
    assert!(
        txt.contains("pkg_b/local_only.txt"),
        "sibling must not inherit pkg_a rule:\n{txt}"
    );
    assert!(!txt.contains("root.log"), "{txt}");
    assert!(!txt.contains("pkg_a/drop.log"), "{txt}");
    assert!(!txt.contains("pkg_a/local_only.txt"), "{txt}");
    assert!(
        !txt.contains("pkg_b/keep.log"),
        "sibling must not inherit pkg_a negation:\n{txt}"
    );
}

#[test]
fn t20_search_text_per_file_and_global_deterministic_truncation() {
    let ws = tempdir().expect("tempdir");
    let mut noisy = String::new();
    for i in 1..=30 {
        noisy.push_str(&format!("call_{i}(needle_sym);\n"));
    }
    noisy.push_str("pub fn needle_sym() {}\n");
    fs::write(ws.path().join("a_noisy.rs"), noisy).expect("write");
    fs::write(
        ws.path().join("b_other.rs"),
        "let _ = needle_sym();\nlet _ = needle_sym();\nlet _ = needle_sym();\n",
    )
    .expect("write");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_read(
        &ops,
        "srch-trunc",
        "search_text",
        json!({
            "query": "needle_sym",
            "max_matches": 5,
            "max_matches_per_file": 3
        }),
    );
    assert!(out.ok, "search failed: {:?}", out.error);
    let lines: Vec<&str> = out.output_preview.lines().collect();
    assert!(
        lines[0].starts_with("a_noisy.rs:31:"),
        "definition must survive per-file cap and rank first:\n{}",
        out.output_preview
    );
    let hit_lines = lines
        .iter()
        .filter(|l| !l.starts_with("... [truncated:"))
        .count();
    assert_eq!(
        hit_lines, 5,
        "should emit exactly 5 hits:\n{}",
        out.output_preview
    );
    assert!(
        out.output_preview
            .contains("truncated: showing 5 of 34 matches across 2 files"),
        "missing truncation footer:\n{}",
        out.output_preview
    );
}

#[test]
fn t21_path_guardrails_reject_traversal_absolute_nul_and_symlinks() {
    let ws = tempdir().expect("tempdir");
    let outside = tempdir().expect("outside");
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "TOP_SECRET_DATA\n").expect("write secret");
    fs::write(ws.path().join("ok.txt"), "hello\n").expect("write ok");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let secret_str = secret.display().to_string();
    let bad_paths = [
        "../outside.txt",
        "sub/../../outside.txt",
        "ok.txt\0.rs",
        secret_str.as_str(),
    ];
    for (idx, bad) in bad_paths.iter().enumerate() {
        assert!(
            !run_read(
                &ops,
                &format!("rd-b-{idx}"),
                "read_file",
                json!({ "path": bad })
            )
            .ok,
            "read_file must reject {bad}"
        );
        assert!(
            !run_mut(
                &ops,
                &format!("ef-b-{idx}"),
                "edit_file",
                json!({ "path": bad, "old_str": "a", "new_str": "b" })
            )
            .ok,
            "edit_file must reject {bad}"
        );
        assert!(
            !run_mut(
                &ops,
                &format!("mr-b-{idx}"),
                "multi_replace",
                json!({ "path": bad, "edits": [{ "old_str": "a", "new_str": "b" }] })
            )
            .ok,
            "multi_replace must reject {bad}"
        );
        assert!(
            !run_read(
                &ops,
                &format!("sr-b-{idx}"),
                "search_text",
                json!({ "query": "SECRET", "path": bad })
            )
            .ok,
            "search_text must reject {bad}"
        );
        assert!(
            !run_read(
                &ops,
                &format!("ls-b-{idx}"),
                "list_symbols",
                json!({ "path": bad })
            )
            .ok,
            "list_symbols must reject {bad}"
        );
    }

    // Attempt symlink escape test if OS permits creating symlinks without elevation.
    let link_path = ws.path().join("escape_link.txt");
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&secret, &link_path).is_ok();
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&secret, &link_path).is_ok();

    if created {
        let rd = run_read(
            &ops,
            "sym-rd",
            "read_file",
            json!({ "path": "escape_link.txt" }),
        );
        assert!(!rd.ok, "symlink escape must be rejected by read_file");
        let sr = run_read(
            &ops,
            "sym-sr",
            "search_text",
            json!({ "query": "TOP_SECRET_DATA" }),
        );
        assert!(sr.ok);
        assert!(!sr.output_preview.contains("TOP_SECRET_DATA"));
    }
}

#[test]
fn t22_large_output_offloads_to_result_store_with_utf8_safety() {
    let ws = tempdir().expect("tempdir");
    let mut big = String::new();
    for i in 1..=120 {
        big.push_str(&format!("中文内容行_{i:03}_abcdefghijklmnopqrstuvwxyz\n"));
    }
    fs::write(ws.path().join("big.txt"), &big).expect("write big");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let budget = 250usize;
    let out = ops
        .execute_single_approved(
            &make_call(
                "rd-big",
                "read_file",
                json!({ "path": "big.txt", "start_line": 1, "end_line": 120 }),
                ToolAccessMode::ReadOnly,
            ),
            budget,
        )
        .expect("exec");

    assert!(out.ok);
    assert!(out.output_preview.len() <= budget);
    let handle = out.offloaded_handle.expect("expected offloaded handle");
    let full = ops
        .read_range(&handle, 0, handle.byte_len)
        .expect("read_range");
    assert_eq!(full.len(), handle.byte_len);
    assert_eq!(sha256_hex(full.as_bytes()), handle.sha256);
    assert!(full.contains("L1: 中文内容行_001_"));
    assert!(full.contains("L120: 中文内容行_120_"));
}

#[test]
fn t23_utf8_cjk_multi_replace_and_closest_snippet() {
    let ws = tempdir().expect("tempdir");
    let orig = "标题 = \"旧系统\"\n描述 = \"原子替换测试与中文截断安全验证\"\n结尾 = true\n";
    let p = ws.path().join("zh.toml");
    fs::write(&p, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let miss = run_mut(
        &ops,
        "zh-miss",
        "multi_replace",
        json!({
            "path": "zh.toml",
            "edits": [{ "old_str": "描述 = \"不存在的文本\"", "new_str": "描述 = \"新文本\"" }]
        }),
    );
    assert!(!miss.ok);
    assert!(miss.error.unwrap_or_default().contains("L2: 描述 ="));

    let ok = run_mut(
        &ops,
        "zh-ok",
        "multi_replace",
        json!({
            "path": "zh.toml",
            "edits": [
                { "old_str": "旧系统", "new_str": "新系统" },
                { "old_str": "结尾 = true", "new_str": "结尾 = false" }
            ]
        }),
    );
    assert!(ok.ok, "zh edit failed: {:?}", ok.error);
    let updated = fs::read_to_string(&p).expect("read");
    assert!(updated.contains("新系统") && updated.contains("结尾 = false"));
}

#[test]
fn t24_list_symbols_directory_respects_gitignore_skips_binary_and_caps() {
    let ws = tempdir().expect("tempdir");
    fs::create_dir_all(ws.path().join("src")).expect("mkdir");
    fs::create_dir_all(ws.path().join("gen")).expect("mkdir");
    fs::write(ws.path().join(".gitignore"), "gen/\n").expect("write");
    fs::write(
        ws.path().join("src/a.rs"),
        "pub fn f1() {}\npub fn f2() {}\npub fn f3() {}\n",
    )
    .expect("write");
    fs::write(ws.path().join("src/b.py"), "def py_one():\n    pass\n").expect("write");
    fs::write(
        ws.path().join("gen/ignored.rs"),
        "pub fn should_ignore() {}\n",
    )
    .expect("write");
    fs::write(ws.path().join("src/notes.md"), "# fn not_code() {}\n").expect("write");
    fs::write(ws.path().join("src/bin.rs"), b"fn x() {}\0\x01\x02").expect("write");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let full = run_read(&ops, "ls-dir", "list_symbols", json!({ "path": "." }));
    assert!(full.ok, "list_symbols dir failed: {:?}", full.error);
    assert!(full.output_preview.contains("f1"));
    assert!(full.output_preview.contains("py_one"));
    assert!(!full.output_preview.contains("should_ignore"));
    assert!(!full.output_preview.contains("not_code"));

    let capped = run_read(
        &ops,
        "ls-cap",
        "list_symbols",
        json!({ "path": ".", "max_symbols": 2 }),
    );
    assert!(capped.ok);
    assert!(capped.output_preview.contains("truncated at max_symbols=2"));
}

#[test]
fn t25_multi_replace_rejects_duplicate_files_in_batch() {
    let ws = tempdir().expect("tempdir");
    let p = ws.path().join("dup.rs");
    fs::write(&p, "let a = 1;\nlet b = 2;\n").expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let out = run_mut(
        &ops,
        "mr-dup-file",
        "multi_replace",
        json!({
            "files": [
                { "path": "dup.rs", "edits": [{ "old_str": "let a = 1;", "new_str": "let a = 10;" }] },
                { "path": "./dup.rs", "edits": [{ "old_str": "let b = 2;", "new_str": "let b = 20;" }] }
            ]
        }),
    );

    assert!(!out.ok);
    assert!(
        out.error
            .unwrap_or_default()
            .contains("duplicate target file")
    );
    assert_eq!(
        fs::read_to_string(&p).expect("read"),
        "let a = 1;\nlet b = 2;\n"
    );
}
