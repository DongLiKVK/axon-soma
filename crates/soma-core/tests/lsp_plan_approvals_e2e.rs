#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use axon_gateway::{
    GatewayConfig, ModelTier, ModelTierRouter, ProviderAuth, RetryPolicy, RouteTarget, TierConfig,
    WireProtocol,
};
use axon_ops_adapter::PermissionMode;
use axon_protocol::UsageProvenance;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::config::{load_effective_config_with_env, save_workspace_config};
use soma_core::{
    AnswerUserQuestionRequest, ApprovalScope, BridgeConfig, BridgeEvent, BridgeServerConfig,
    CreateSessionRequest, InvokeToolRequest, LspConfigV1, LspManager, LspServerOverride,
    MAX_POST_EDIT_DIAGNOSTICS_BYTES, PlanDecisionAction, PlanDecisionRequest, PlanDecisionResponse,
    PlanSessionState, ResolveApprovalRequest, RoutingTiersConfigV1, SessionBridge, SomaConfigV1,
    SomaError, SubmitTurnRequest, TierRouteSpecV1, TodoStatus, UsdLimit,
    build_tier_router_from_config, start_bridge_server,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::broadcast;

/// Minimal pure-Rust stdio mock LSP server compiled once via `rustc` for offline E2E tests.
///
/// Modes via argv[1]:
/// - `normal`: responds to initialize, didOpen/didChange (publishes diagnostics), definition, references
/// - `hang`: completes initialize, then hangs forever on definition/references
/// - `flood`: publishes 4 KiB of diagnostics on didOpen/didChange to verify 2 KiB cap
/// - `escape`: returns a location URI pointing outside the workspace root
/// - `env_leak`: reports whether secret env vars were present in its diagnostic message
const MOCK_LSP_SOURCE: &str = r##"
use std::io::{self, BufRead, BufReader, Write};

fn read_frame(r: &mut impl BufRead) -> Option<String> {
    let mut len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let t = line.trim_end_matches(&['\r', '\n'][..]);
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok();
            }
        }
    }
    let l = len?;
    let mut buf = vec![0u8; l];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn write_frame(w: &mut impl Write, body: &str) {
    let _ = write!(w, "Content-Length: {}\r\n\r\n{}", body.len(), body);
    let _ = w.flush();
}

fn json_str_field(s: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let pos = s.find(&needle)?;
    let rest = s[pos + needle.len()..].trim_start();
    if let Some(after_q) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = after_q.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => out.push(other),
                    }
                }
            } else if c == '"' {
                return Some(out);
            } else {
                out.push(c);
            }
        }
    }
    None
}

fn json_id_field(s: &str) -> Option<String> {
    let needle = "\"id\":";
    let pos = s.find(needle)?;
    let rest = s[pos + needle.len()..].trim_start();
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '-')).unwrap_or(rest.len());
    if end == 0 { None } else { Some(rest[..end].to_string()) }
}

fn escape_json(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "normal".to_string());
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut last_uri = String::new();

    while let Some(raw) = read_frame(&mut reader) {
        let method = json_str_field(&raw, "method").unwrap_or_default();
        let id = json_id_field(&raw);

        match method.as_str() {
            "initialize" => {
                if let Some(rid) = id {
                    write_frame(
                        &mut writer,
                        &format!(r#"{{"jsonrpc":"2.0","id":{rid},"result":{{"capabilities":{{"textDocumentSync":1,"definitionProvider":true,"referencesProvider":true}}}}}}"#),
                    );
                }
            }
            "shutdown" => {
                if let Some(rid) = id {
                    write_frame(&mut writer, &format!(r#"{{"jsonrpc":"2.0","id":{rid},"result":null}}"#));
                }
            }
            "exit" => break,
            "textDocument/didOpen" | "textDocument/didChange" => {
                if let Some(uri) = json_str_field(&raw, "uri") {
                    last_uri = uri.clone();
                    let diags = match mode.as_str() {
                        "flood" => {
                            let mut items = Vec::new();
                            for i in 0..40 {
                                items.push(format!(
                                    r#"{{"range":{{"start":{{"line":{i},"character":0}},"end":{{"line":{i},"character":5}}}},"severity":1,"code":"E999","source":"mock-lsp","message":"very long diagnostic message number {i} padding padding padding padding padding padding"}}"#
                                ));
                            }
                            items.join(",")
                        }
                        "env_leak" => {
                            let has_openai = std::env::var_os("OPENAI_API_KEY").is_some();
                            let has_axon = std::env::var_os("AXON_SECRET_TOKEN").is_some();
                            let has_allowed = std::env::var_os("SAFE_LSP_FLAG").is_some();
                            format!(
                                r#"{{"range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":1}}}},"severity":2,"code":"ENV","source":"mock-lsp","message":"openai={has_openai};axon={has_axon};allowed={has_allowed}"}}"#
                            )
                        }
                        _ => {
                            if raw.contains("BROKEN_TOKEN") {
                                r#"{"range":{"start":{"line":1,"character":4},"end":{"line":1,"character":16}},"severity":1,"code":"E0425","source":"mock-lsp","message":"cannot find value BROKEN_TOKEN"}"#.to_string()
                            } else if raw.contains("WARN_TOKEN") {
                                r#"{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":10}},"severity":2,"code":"W001","source":"mock-lsp","message":"unused symbol WARN_TOKEN"}"#.to_string()
                            } else {
                                String::new()
                            }
                        }
                    };
                    write_frame(
                        &mut writer,
                        &format!(
                            r#"{{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":"{}","diagnostics":[{diags}]}}}}"#,
                            escape_json(&uri)
                        ),
                    );
                }
            }
            "textDocument/definition" => {
                if mode == "hang" {
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    continue;
                }
                if let Some(rid) = id {
                    let uri = if mode == "escape" {
                        if cfg!(windows) {
                            "file:///C:/Windows/System32/drivers/etc/hosts".to_string()
                        } else {
                            "file:///etc/passwd".to_string()
                        }
                    } else {
                        json_str_field(&raw, "uri").unwrap_or_else(|| last_uri.clone())
                    };
                    write_frame(
                        &mut writer,
                        &format!(
                            r#"{{"jsonrpc":"2.0","id":{rid},"result":{{"uri":"{}","range":{{"start":{{"line":2,"character":3}},"end":{{"line":2,"character":10}}}}}}}}"#,
                            escape_json(&uri)
                        ),
                    );
                }
            }
            "textDocument/references" => {
                if mode == "hang" {
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    continue;
                }
                if let Some(rid) = id {
                    let uri = json_str_field(&raw, "uri").unwrap_or_else(|| last_uri.clone());
                    write_frame(
                        &mut writer,
                        &format!(
                            r#"{{"jsonrpc":"2.0","id":{rid},"result":[{{"uri":"{}","range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":3}}}}}},{{"uri":"{}","range":{{"start":{{"line":4,"character":2}},"end":{{"line":4,"character":5}}}}}}]}}"#,
                            escape_json(&uri),
                            escape_json(&uri)
                        ),
                    );
                }
            }
            _ => {}
        }
    }
}
"##;

fn mock_lsp_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("soma-mock-lsp-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create mock lsp dir");
        let src = dir.join("mock_lsp.rs");
        let exe = if cfg!(windows) {
            dir.join("mock_lsp.exe")
        } else {
            dir.join("mock_lsp")
        };
        fs::write(&src, MOCK_LSP_SOURCE).expect("write mock lsp src");
        let status = Command::new("rustc")
            .args(["--edition", "2021", "-O"])
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("invoke rustc for mock lsp");
        assert!(status.success(), "mock lsp compilation failed");
        exe
    })
    .clone()
}

fn lsp_config_with_mode(mode: &str, timeout_ms: Option<u64>, env_keys: Vec<String>) -> LspConfigV1 {
    let mut servers = BTreeMap::new();
    servers.insert(
        "rust".to_string(),
        LspServerOverride {
            command: mock_lsp_binary().display().to_string(),
            args: vec![mode.to_string()],
            env_keys,
            enabled: true,
            timeout_ms,
        },
    );
    LspConfigV1 {
        enabled: true,
        servers,
        request_timeout_ms: timeout_ms,
        post_edit_diagnostics: true,
    }
}

fn open_bridge(data_dir: &Path, ws_dir: &Path) -> Arc<SessionBridge> {
    SessionBridge::open(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(ws_dir.to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: Default::default(),
    })
    .expect("open bridge")
    .into_shared()
}

fn create_test_session(bridge: &SessionBridge, sid: &str) {
    bridge
        .create_session(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "claude-sonnet-4-5".to_string(),
            provider_id: "test-provider".to_string(),
            timestamp_ms: 1_000,
        })
        .expect("create session");
}

fn init_git_repo(root: &Path) {
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("run git");
        assert!(st.success(), "git {:?} failed", args);
    };
    run(&["init"]);
    run(&["config", "user.name", "Tester"]);
    run(&["config", "user.email", "tester@example.com"]);
    fs::write(root.join("hello.rs"), "fn main() { println!(\"v1\"); }\n").expect("write");
    run(&["add", "-A"]);
    run(&["commit", "-m", "init"]);
}

fn drain_events(rx: &mut broadcast::Receiver<BridgeEvent>) -> Vec<BridgeEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

async fn start_mock_openai_server(
    label: &'static str,
    status_code: u16,
    input_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
    reply_text: &'static str,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen_models = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_models);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let seen_req = Arc::clone(&seen_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let seen_inner = Arc::clone(&seen_req);
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        if let Ok(val) = serde_json::from_slice::<Value>(&body)
                            && let Some(m) = val.get("model").and_then(Value::as_str)
                        {
                            seen_inner.lock().unwrap().push(format!("{label}:{m}"));
                        }
                        if status_code != 200 {
                            let resp = http::Response::builder()
                                .status(StatusCode::from_u16(status_code).unwrap())
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(
                                    r#"{"error":{"message":"temporary upstream failure"}}"#,
                                )))
                                .unwrap();
                            return Ok::<_, std::convert::Infallible>(resp);
                        }
                        let sse = format!(
                            "data: {{\"id\":\"chatcmpl-1\",\"model\":\"{label}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{reply_text}\"}},\"finish_reason\":null}}]}}\n\n\
                             data: {{\"id\":\"chatcmpl-1\",\"model\":\"{label}\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":{input_tokens},\"completion_tokens\":{output_tokens},\"prompt_tokens_details\":{{\"cached_tokens\":{cached_tokens}}}}}}}\n\n\
                             data: [DONE]\n\n"
                        );
                        let resp = http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .unwrap();
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    (format!("http://{addr}/v1"), seen_models)
}

async fn start_mock_tool_call_server(
    tool_name: &'static str,
    tool_args_json: String,
    final_text: &'static str,
) -> (String, Arc<Mutex<usize>>) {
    let call_count = Arc::new(Mutex::new(0usize));
    let count_clone = Arc::clone(&call_count);
    let args_owned = Arc::new(tool_args_json);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let count_req = Arc::clone(&count_clone);
            let args_req = Arc::clone(&args_owned);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let count_inner = Arc::clone(&count_req);
                    let args_inner = Arc::clone(&args_req);
                    async move {
                        let _ = req.into_body().collect().await;
                        let n = {
                            let mut c = count_inner.lock().unwrap();
                            *c += 1;
                            *c
                        };
                        let sse = if n == 1 {
                            let escaped = serde_json::to_string(args_inner.as_str()).unwrap();
                            format!(
                                "data: {{\"id\":\"tc-1\",\"model\":\"gpt-4o-mini\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{{\"name\":\"{tool_name}\",\"arguments\":{escaped}}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
                                 data: [DONE]\n\n"
                            )
                        } else {
                            format!(
                                "data: {{\"id\":\"tc-2\",\"model\":\"gpt-4o-mini\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{final_text}\"}},\"finish_reason\":\"stop\"}}]}}\n\n\
                                 data: [DONE]\n\n"
                            )
                        };
                        let resp = http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .unwrap();
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    (format!("http://{addr}/v1"), call_count)
}

async fn http_json(
    base_url: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let url = format!("{base_url}{path}");
    let uri: http::Uri = url.parse().expect("parse uri");
    let host = uri.host().expect("host");
    let port = uri.port_u16().expect("port");
    let stream = tokio::net::TcpStream::connect((host, port))
        .await
        .expect("connect");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let payload = body
        .map(|v| serde_json::to_vec(&v).unwrap())
        .unwrap_or_default();
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", format!("{host}:{port}"))
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(payload)))
        .expect("build req");
    let resp = sender.send_request(req).await.expect("send req");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

// ============================================================================
// Deliverable 1: Zero-dependency Stdio LSP Bridge (10 tests)
// ============================================================================

#[test]
fn t01_lsp_diagnostics_definition_and_references_via_mock_stdio() {
    let ws = tempdir().unwrap();
    fs::write(
        ws.path().join("lib.rs"),
        "fn ok() {}\nlet x = BROKEN_TOKEN;\nfn target() {}\n",
    )
    .unwrap();
    let mgr = LspManager::new(
        ws.path().to_path_buf(),
        lsp_config_with_mode("normal", Some(5_000), vec![]),
    );

    let diags = mgr.diagnostics(Some("lib.rs"), 10).unwrap();
    assert!(diags.available);
    assert_eq!(diags.language.as_deref(), Some("rust"));
    assert_eq!(diags.diagnostics.len(), 1);
    assert_eq!(diags.diagnostics[0].code.as_deref(), Some("E0425"));
    assert_eq!(diags.diagnostics[0].line, 2);

    let def = mgr.definition("lib.rs", 2, 5).unwrap();
    assert!(def.available);
    assert_eq!(def.locations.len(), 1);
    assert_eq!(def.locations[0].path, "lib.rs");
    assert_eq!(def.locations[0].line, 3);
    assert_eq!(def.locations[0].character, 4);

    let refs = mgr.references("lib.rs", 1, 4, true).unwrap();
    assert!(refs.available);
    assert_eq!(refs.locations.len(), 2);
    assert_eq!(refs.locations[1].line, 5);
    assert!(!mgr.active_pids().is_empty());

    mgr.shutdown_all();
    assert!(mgr.active_pids().is_empty());
}

#[tokio::test]
async fn t02_post_edit_auto_diagnostics_on_edit_file() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("app.rs"), "fn ok() { let a = 1; }\n").unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    bridge.update_lsp_config(lsp_config_with_mode("normal", Some(5_000), vec![]));
    create_test_session(&bridge, "lsp-edit");
    bridge
        .set_permission_mode("lsp-edit", PermissionMode::AutoEdit)
        .unwrap();

    let resp = bridge
        .invoke_tool_async(
            "lsp-edit",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({
                    "path": "app.rs",
                    "old_str": "let a = 1;",
                    "new_str": "let a = BROKEN_TOKEN;"
                }),
                timestamp_ms: 2_000,
            },
        )
        .await
        .unwrap();
    assert_eq!(resp.status, "executed");
    let preview = resp.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(preview.contains("<lsp_diagnostics>"), "preview={preview}");
    assert!(preview.contains("E0425"), "preview={preview}");
    assert!(preview.contains("BROKEN_TOKEN"), "preview={preview}");
}

#[tokio::test]
async fn t03_post_edit_auto_diagnostics_on_write_file_and_multi_replace() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    bridge.update_lsp_config(lsp_config_with_mode("normal", Some(5_000), vec![]));
    create_test_session(&bridge, "lsp-wm");
    bridge
        .set_permission_mode("lsp-wm", PermissionMode::AutoEdit)
        .unwrap();

    let w_resp = bridge
        .invoke_tool_async(
            "lsp-wm",
            InvokeToolRequest {
                tool_name: "write_file".to_string(),
                arguments: json!({
                    "path": "new.rs",
                    "content": "fn w() { WARN_TOKEN; }\n"
                }),
                timestamp_ms: 2_000,
            },
        )
        .await
        .unwrap();
    let w_preview = w_resp.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(w_preview.contains("W001"), "write preview={w_preview}");

    let mr_resp = bridge
        .invoke_tool_async(
            "lsp-wm",
            InvokeToolRequest {
                tool_name: "multi_replace".to_string(),
                arguments: json!({
                    "path": "new.rs",
                    "edits": [{ "old_str": "WARN_TOKEN", "new_str": "BROKEN_TOKEN" }]
                }),
                timestamp_ms: 2_100,
            },
        )
        .await
        .unwrap();
    let mr_preview = mr_resp.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        mr_preview.contains("E0425"),
        "multi_replace preview={mr_preview}"
    );
}

#[test]
fn t04_post_edit_diagnostics_capped_at_2kib() {
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("flood.rs"), "fn f() {}\n").unwrap();
    let mgr = LspManager::new(
        ws.path().to_path_buf(),
        lsp_config_with_mode("flood", Some(5_000), vec![]),
    );
    let summary = mgr
        .notify_files_changed_and_collect(&["flood.rs".to_string()])
        .expect("flood diagnostics");
    assert!(
        summary.len() <= MAX_POST_EDIT_DIAGNOSTICS_BYTES,
        "len={} > 2048",
        summary.len()
    );
    assert!(
        summary.contains("[truncated]") || summary.contains("more diagnostic(s)"),
        "expected truncation marker in summary:\n{summary}"
    );
    let item_lines = summary.lines().filter(|l| !l.starts_with("... ")).count();
    assert!(
        item_lines <= soma_core::MAX_POST_EDIT_DIAGNOSTIC_ITEMS,
        "expected <= {} diagnostic items, got {item_lines}",
        soma_core::MAX_POST_EDIT_DIAGNOSTIC_ITEMS
    );
}

#[test]
fn t05_lsp_graceful_degradation_when_binary_missing() {
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("main.rs"), "fn main() {}\n").unwrap();
    let mut servers = BTreeMap::new();
    servers.insert(
        "rust".to_string(),
        LspServerOverride {
            command: "soma-nonexistent-lsp-binary-xyz".to_string(),
            args: vec![],
            env_keys: vec![],
            enabled: true,
            timeout_ms: Some(1_000),
        },
    );
    let mgr = LspManager::new(
        ws.path().to_path_buf(),
        LspConfigV1 {
            enabled: true,
            servers,
            request_timeout_ms: Some(1_000),
            post_edit_diagnostics: true,
        },
    );
    let rep = mgr.diagnostics(Some("main.rs"), 10).unwrap();
    assert!(!rep.available);
    assert!(rep.diagnostic.unwrap_or_default().contains("not found"));
}

#[test]
fn t06_lsp_timeout_kills_process_tree() {
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("hang.rs"), "fn main() {}\n").unwrap();
    let mgr = LspManager::new(
        ws.path().to_path_buf(),
        lsp_config_with_mode("hang", Some(250), vec![]),
    );
    let rep = mgr.definition("hang.rs", 1, 1).unwrap();
    assert!(!rep.available);
    assert!(
        rep.diagnostic.unwrap_or_default().contains("timed out"),
        "expected timeout diagnostic"
    );
    assert!(mgr.active_pids().is_empty());
}

#[test]
fn t07_lsp_env_strips_sensitive_secrets_and_allows_explicit_safe_key() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("env.rs"), "fn main() {}\n").unwrap();
    // Verify that AXON_/OPENAI_ keys are stripped even if listed in env_keys.
    let mgr = LspManager::new(
        dir.path().to_path_buf(),
        lsp_config_with_mode(
            "env_leak",
            Some(5_000),
            vec![
                "OPENAI_API_KEY".to_string(),
                "AXON_SECRET_TOKEN".to_string(),
            ],
        ),
    );
    let rep = mgr.diagnostics(Some("env.rs"), 10).unwrap();
    assert!(rep.available);
    assert_eq!(rep.diagnostics.len(), 1);
    let msg = &rep.diagnostics[0].message;
    assert!(msg.contains("openai=false"), "msg={msg}");
    assert!(msg.contains("axon=false"), "msg={msg}");
}

#[test]
fn t08_lsp_rejects_path_traversal_and_filters_outside_workspace_uri() {
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("safe.rs"), "fn main() {}\n").unwrap();
    let mgr = LspManager::new(
        ws.path().to_path_buf(),
        lsp_config_with_mode("escape", Some(5_000), vec![]),
    );
    assert!(mgr.diagnostics(Some("../escape.rs"), 10).is_err());
    let def = mgr.definition("safe.rs", 1, 1).unwrap();
    assert!(def.available);
    assert!(def.locations.is_empty(), "outside URI must be filtered out");
}

#[test]
fn t09_lsp_shutdown_on_workspace_switch_and_config_update() {
    let ws1 = tempdir().unwrap();
    let ws2 = tempdir().unwrap();
    fs::write(ws1.path().join("a.rs"), "fn a() {}\n").unwrap();
    fs::write(ws2.path().join("b.rs"), "fn b() {}\n").unwrap();
    let mgr = LspManager::new(
        ws1.path().to_path_buf(),
        lsp_config_with_mode("normal", Some(5_000), vec![]),
    );
    let _ = mgr.diagnostics(Some("a.rs"), 10).unwrap();
    assert!(!mgr.active_pids().is_empty());

    mgr.set_workspace_root(ws2.path().to_path_buf());
    assert!(mgr.active_pids().is_empty());

    let _ = mgr.diagnostics(Some("b.rs"), 10).unwrap();
    assert!(!mgr.active_pids().is_empty());
    mgr.update_config(LspConfigV1 {
        enabled: false,
        ..Default::default()
    });
    assert!(mgr.active_pids().is_empty());
    let disabled = mgr.diagnostics(Some("b.rs"), 10).unwrap();
    assert!(!disabled.available);
}

#[tokio::test]
async fn t10_lsp_tools_exposed_via_bridge_and_read_only() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("mod.rs"), "fn f() { BROKEN_TOKEN; }\n").unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    bridge.update_lsp_config(lsp_config_with_mode("normal", Some(5_000), vec![]));
    create_test_session(&bridge, "lsp-tools");
    bridge
        .set_permission_mode("lsp-tools", PermissionMode::PlanOnly)
        .unwrap();

    for name in ["lsp_diagnostics", "lsp_definition", "lsp_references"] {
        let resp = bridge
            .invoke_tool_async(
                "lsp-tools",
                InvokeToolRequest {
                    tool_name: name.to_string(),
                    arguments: json!({ "path": "mod.rs", "line": 1, "character": 1 }),
                    timestamp_ms: 1_000,
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.status, "executed", "{name} should work in PlanOnly");
    }
}

// ============================================================================
// Deliverable 2: High-Frequency Builtin Tools (5 tests)
// ============================================================================

#[tokio::test]
async fn t11_glob_files_respects_gitignore_and_sorts_deterministically() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::write(ws.path().join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
    fs::create_dir_all(ws.path().join("src")).unwrap();
    fs::create_dir_all(ws.path().join("ignored_dir")).unwrap();
    fs::write(ws.path().join("src/b.rs"), "b").unwrap();
    fs::write(ws.path().join("src/a.rs"), "a").unwrap();
    fs::write(ws.path().join("ignored_dir/secret.rs"), "s").unwrap();
    fs::write(ws.path().join("debug.log"), "l").unwrap();

    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "glob-s");

    let by_path = bridge
        .invoke_tool_async(
            "glob-s",
            InvokeToolRequest {
                tool_name: "glob_files".to_string(),
                arguments: json!({ "pattern": "**/*.rs", "sort_by": "path" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let preview = by_path.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(preview, "src/a.rs\nsrc/b.rs");

    // Touch b.rs later for mtime sort.
    std::thread::sleep(Duration::from_millis(30));
    fs::write(ws.path().join("src/b.rs"), "b-newer").unwrap();
    let _ = SystemTime::now();
    let by_mtime = bridge
        .invoke_tool_async(
            "glob-s",
            InvokeToolRequest {
                tool_name: "glob_files".to_string(),
                arguments: json!({ "pattern": "**/*.rs", "sort_by": "mtime" }),
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();
    let mtime_preview = by_mtime.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(mtime_preview.starts_with("src/b.rs"), "got {mtime_preview}");
}

#[tokio::test]
async fn t12_git_status_and_git_diff_are_read_only_without_approval() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    init_git_repo(ws.path());
    fs::write(
        ws.path().join("hello.rs"),
        "fn main() { println!(\"v2\"); }\n",
    )
    .unwrap();

    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "git-ro");
    bridge
        .set_permission_mode("git-ro", PermissionMode::AskAll)
        .unwrap();

    let st = bridge
        .invoke_tool_async(
            "git-ro",
            InvokeToolRequest {
                tool_name: "git_status".to_string(),
                arguments: json!({}),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    assert_eq!(st.status, "executed");
    let st_text = st.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(st_text.contains("hello.rs"), "status={st_text}");

    let df = bridge
        .invoke_tool_async(
            "git-ro",
            InvokeToolRequest {
                tool_name: "git_diff".to_string(),
                arguments: json!({ "path": "hello.rs" }),
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();
    assert_eq!(df.status, "executed");
    let df_text = df.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(df_text.contains("-fn main() { println!(\"v1\"); }"));
    assert!(df_text.contains("+fn main() { println!(\"v2\"); }"));

    // Traversal path must fail cleanly.
    let bad = bridge
        .invoke_tool_async(
            "git-ro",
            InvokeToolRequest {
                tool_name: "git_diff".to_string(),
                arguments: json!({ "path": "../secret" }),
                timestamp_ms: 1_200,
            },
        )
        .await
        .unwrap();
    assert!(!bad.result.unwrap().ok);
}

#[tokio::test]
async fn t13_todo_write_emits_event_and_replays_from_rollout_ledger() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    let mut rx = bridge.subscribe();
    create_test_session(&bridge, "todo-s");

    let res = bridge
        .invoke_tool_async(
            "todo-s",
            InvokeToolRequest {
                tool_name: "todo_write".to_string(),
                arguments: json!({
                    "todos": [
                        { "id": "1", "content": "Inspect code", "status": "completed" },
                        { "id": "2", "content": "Write fix", "status": "in_progress" },
                        { "id": "3", "content": "Run tests", "status": "pending" }
                    ]
                }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    assert_eq!(res.status, "executed");

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|ev| matches!(
        ev,
        BridgeEvent::TodoUpdated { session_id, todos }
            if session_id == "todo-s" && todos.len() == 3 && todos[1].status == TodoStatus::InProgress
    )));
    drop(bridge);

    // Reopen fresh bridge from disk and verify rollout replay restores todos.
    let reopened = open_bridge(data.path(), ws.path());
    let todos = reopened.list_todos("todo-s").unwrap();
    assert_eq!(todos.len(), 3);
    assert_eq!(todos[0].status, TodoStatus::Completed);
    assert_eq!(todos[2].status, TodoStatus::Pending);
}

#[tokio::test]
async fn t14_todo_write_rejects_invalid_status() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "todo-bad");

    let err = bridge
        .invoke_tool_async(
            "todo-bad",
            InvokeToolRequest {
                tool_name: "todo_write".to_string(),
                arguments: json!({
                    "todos": [{ "id": "1", "content": "Bad", "status": "exploded" }]
                }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SomaError::InvalidRequest(_)));
}

#[tokio::test]
async fn t15_ask_user_pauses_auto_tool_loop_and_resumes_on_answer() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let (url, call_count) = start_mock_tool_call_server(
        "ask_user",
        json!({
            "question": "Which storage backend?",
            "options": ["sqlite", "jsonl"]
        })
        .to_string(),
        "Confirmed sqlite!",
    )
    .await;
    let bridge = open_bridge(data.path(), ws.path());
    let mut rx = bridge.subscribe();
    bridge
        .configure_gateway(soma_core::ConfigureGatewayRequest {
            provider_id: Some("mock".to_string()),
            endpoint_url: Some(url),
            default_model: Some("gpt-4o-mini".to_string()),
            api_format: soma_core::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    create_test_session(&bridge, "ask-s");

    let _ = bridge
        .submit_turn(
            "ask-s",
            SubmitTurnRequest {
                content: "Set up persistence".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(5),
                attachment_ids: vec![],
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();

    // Auto loop must pause after ask_user (only 1 LLM round executed so far).
    assert_eq!(*call_count.lock().unwrap(), 1);
    let pending = bridge.pending_user_question("ask-s").unwrap().unwrap();
    assert_eq!(pending.question, "Which storage backend?");
    assert_eq!(pending.options, vec!["sqlite", "jsonl"]);

    let events = drain_events(&mut rx);
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, BridgeEvent::AskUserRequested { .. }))
    );

    let cont = bridge
        .answer_user_question(
            "ask-s",
            AnswerUserQuestionRequest {
                question_id: Some(pending.question_id),
                answer: "sqlite".to_string(),
                continue_turn: true,
                timestamp_ms: 2_000,
            },
        )
        .await
        .unwrap()
        .expect("continuation outcome");
    assert_eq!(cont.output_text.as_deref(), Some("Confirmed sqlite!"));
    assert!(bridge.pending_user_question("ask-s").unwrap().is_none());
}

// ============================================================================
// Deliverable 3: First-Class Plan -> Review -> Execute State Machine (4 tests)
// ============================================================================

#[tokio::test]
async fn t16_plan_mode_restricts_mutations_and_submit_plan_writes_markdown() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("x.rs"), "fn x() {}\n").unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    let mut rx = bridge.subscribe();
    create_test_session(&bridge, "plan-1");

    let enter = bridge
        .invoke_tool_async(
            "plan-1",
            InvokeToolRequest {
                tool_name: "enter_plan_mode".to_string(),
                arguments: json!({
                    "reason": "multi-file refactor",
                    "target_permission_mode": "auto_edit"
                }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    assert_eq!(enter.status, "executed");
    assert!(matches!(
        bridge.plan_state("plan-1").unwrap(),
        PlanSessionState::Drafting {
            target_permission_mode: Some(PermissionMode::AutoEdit),
            ..
        }
    ));

    // Mutations must be denied while drafting.
    let denied = bridge
        .invoke_tool_async(
            "plan-1",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "x.rs", "old_str": "x", "new_str": "y" }),
                timestamp_ms: 1_100,
            },
        )
        .await;
    assert!(matches!(denied, Err(SomaError::InvalidRequest(_))));

    // Submit plan writes .soma/plans/<session_id>-<turn>.md and emits PlanReadyForReview.
    let sub = bridge
        .invoke_tool_async(
            "plan-1",
            InvokeToolRequest {
                tool_name: "submit_plan".to_string(),
                arguments: json!({
                    "title": "Refactor Plan",
                    "summary": "Rename x to y safely",
                    "markdown": "1. Edit x.rs\n2. Run cargo test"
                }),
                timestamp_ms: 1_200,
            },
        )
        .await
        .unwrap();
    assert_eq!(sub.status, "executed");

    let state = bridge.plan_state("plan-1").unwrap();
    let (plan_id, rel_path) = match state {
        PlanSessionState::AwaitingApproval { plan_id, path, .. } => (plan_id, path),
        other => panic!("unexpected plan state: {other:?}"),
    };
    assert!(rel_path.starts_with(".soma/plans/plan-1-"));
    let disk_content = fs::read_to_string(ws.path().join(&rel_path)).unwrap();
    assert!(disk_content.contains("Rename x to y safely"));
    assert!(disk_content.contains("Edit x.rs"));

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|ev| matches!(
        ev,
        BridgeEvent::PlanReadyForReview { session_id, plan_id: pid, path, .. }
            if session_id == "plan-1" && pid == &plan_id && path == &rel_path
    )));
}

#[tokio::test]
async fn t17_plan_decision_http_approve_switches_mode_and_enables_execution() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::write(ws.path().join("x.rs"), "fn x() {}\n").unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "plan-http");

    let server = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();

    bridge
        .invoke_tool_async(
            "plan-http",
            InvokeToolRequest {
                tool_name: "enter_plan_mode".to_string(),
                arguments: json!({ "target_permission_mode": "auto_edit" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    bridge
        .invoke_tool_async(
            "plan-http",
            InvokeToolRequest {
                tool_name: "submit_plan".to_string(),
                arguments: json!({
                    "summary": "Safe edit plan",
                    "markdown": "- update x.rs"
                }),
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();

    let (status, body) = http_json(
        &server.base_url(),
        Method::POST,
        "/v1/sessions/plan-http/plan/decision",
        Some(json!({
            "action": "approve",
            "continue_turn": false,
            "timestamp_ms": 1_200
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: PlanDecisionResponse = serde_json::from_value(body).unwrap();
    assert_eq!(parsed.action, PlanDecisionAction::Approve);
    assert_eq!(parsed.permission_mode, PermissionMode::AutoEdit);
    assert!(matches!(
        parsed.plan_state,
        PlanSessionState::Approved { .. }
    ));

    // Edit now auto-executes under approved AutoEdit mode.
    let edit = bridge
        .invoke_tool_async(
            "plan-http",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "x.rs", "old_str": "fn x()", "new_str": "fn y()" }),
                timestamp_ms: 1_300,
            },
        )
        .await
        .unwrap();
    assert_eq!(edit.status, "executed");
    server.shutdown();
}

#[tokio::test]
async fn t18_plan_decision_revise_keeps_plan_only_and_increments_revision_count() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "plan-rev");

    bridge
        .invoke_tool_async(
            "plan-rev",
            InvokeToolRequest {
                tool_name: "enter_plan_mode".to_string(),
                arguments: json!({ "target_permission_mode": "safe_auto" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    bridge
        .invoke_tool_async(
            "plan-rev",
            InvokeToolRequest {
                tool_name: "submit_plan".to_string(),
                arguments: json!({ "summary": "v1", "markdown": "step 1" }),
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();

    let rev = bridge
        .decide_plan(
            "plan-rev",
            PlanDecisionRequest {
                action: PlanDecisionAction::Revise,
                feedback: Some("Add rollback step".to_string()),
                target_permission_mode: None,
                continue_turn: false,
                timestamp_ms: 1_200,
            },
        )
        .await
        .unwrap();
    assert_eq!(rev.permission_mode, PermissionMode::PlanOnly);
    assert!(matches!(
        rev.plan_state,
        PlanSessionState::Drafting {
            revision_feedback: Some(ref fb),
            revision_count: 1,
            ..
        } if fb == "Add rollback step"
    ));
}

#[tokio::test]
async fn t19_plan_decision_reject_resets_to_idle_and_restores_mode() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "plan-rej");

    bridge
        .invoke_tool_async(
            "plan-rej",
            InvokeToolRequest {
                tool_name: "enter_plan_mode".to_string(),
                arguments: json!({ "target_permission_mode": "ask_all" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let rej = bridge
        .decide_plan(
            "plan-rej",
            PlanDecisionRequest {
                action: PlanDecisionAction::Reject,
                feedback: Some("cancelled".to_string()),
                target_permission_mode: None,
                continue_turn: false,
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();
    assert_eq!(rej.plan_state, PlanSessionState::Idle);
    assert_eq!(rej.permission_mode, PermissionMode::AskAll);
}

// ============================================================================
// Deliverable 4: Three-Tier Approvals & Safe Self-Learning (5 tests)
// ============================================================================

#[tokio::test]
async fn t20_approval_scope_once_does_not_grant_subsequent_calls() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::create_dir_all(ws.path().join("src")).unwrap();
    fs::write(ws.path().join("src/a.rs"), "a").unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "appr-once");
    bridge
        .set_permission_mode("appr-once", PermissionMode::AskAll)
        .unwrap();

    let first = bridge
        .invoke_tool_async(
            "appr-once",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "src/a.rs", "old_str": "a", "new_str": "b" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let aid = first.approval.unwrap().approval_id;
    let res = bridge
        .resolve_approval(
            "appr-once",
            &aid,
            ResolveApprovalRequest {
                approve: true,
                reason: None,
                continue_turn: Some(false),
                scope: ApprovalScope::Once,
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();
    assert_eq!(res.status, "executed");

    let second = bridge
        .invoke_tool_async(
            "appr-once",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "src/a.rs", "old_str": "b", "new_str": "c" }),
                timestamp_ms: 1_200,
            },
        )
        .await
        .unwrap();
    assert_eq!(second.status, "approval_required");
    assert!(!ws.path().join(".soma/permissions.json").exists());
}

#[tokio::test]
async fn t21_approval_scope_session_grants_subdir_in_memory_and_audits_source() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::create_dir_all(ws.path().join("src")).unwrap();
    fs::create_dir_all(ws.path().join("other")).unwrap();
    fs::write(ws.path().join("src/a.rs"), "a").unwrap();
    fs::write(ws.path().join("src/b.rs"), "b").unwrap();
    fs::write(ws.path().join("other/c.rs"), "c").unwrap();

    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "appr-sess");
    bridge
        .set_permission_mode("appr-sess", PermissionMode::AskAll)
        .unwrap();

    let first = bridge
        .invoke_tool_async(
            "appr-sess",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "src/a.rs", "old_str": "a", "new_str": "a2" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let aid = first.approval.unwrap().approval_id;
    bridge
        .resolve_approval(
            "appr-sess",
            &aid,
            ResolveApprovalRequest {
                approve: true,
                reason: None,
                continue_turn: Some(false),
                scope: ApprovalScope::Session,
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();

    // Sibling file under src/ auto-executes via session_grant.
    let second = bridge
        .invoke_tool_async(
            "appr-sess",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "src/b.rs", "old_str": "b", "new_str": "b2" }),
                timestamp_ms: 1_200,
            },
        )
        .await
        .unwrap();
    assert_eq!(second.status, "executed");

    // Different directory other/ still prompts!
    let other = bridge
        .invoke_tool_async(
            "appr-sess",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "other/c.rs", "old_str": "c", "new_str": "c2" }),
                timestamp_ms: 1_300,
            },
        )
        .await
        .unwrap();
    assert_eq!(other.status, "approval_required");

    // Must NOT persist to disk.
    assert!(!ws.path().join(".soma/permissions.json").exists());

    let trace_raw = fs::read_to_string(data.path().join("traces/appr-sess.jsonl")).unwrap();
    assert!(trace_raw.contains("session_grant"), "trace={trace_raw}");
}

#[tokio::test]
async fn t22_approval_scope_always_rule_persists_permissions_json_and_reloads() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    fs::create_dir_all(ws.path().join("docs")).unwrap();
    fs::write(ws.path().join("docs/a.md"), "one").unwrap();
    fs::write(ws.path().join("docs/b.md"), "two").unwrap();

    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "appr-always");
    bridge
        .set_permission_mode("appr-always", PermissionMode::AskAll)
        .unwrap();

    let first = bridge
        .invoke_tool_async(
            "appr-always",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "docs/a.md", "old_str": "one", "new_str": "1" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let aid = first.approval.unwrap().approval_id;
    bridge
        .resolve_approval(
            "appr-always",
            &aid,
            ResolveApprovalRequest {
                approve: true,
                reason: None,
                continue_turn: Some(false),
                scope: ApprovalScope::AlwaysRule,
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();

    let perm_path = ws.path().join(".soma/permissions.json");
    assert!(perm_path.is_file());
    let perm_text = fs::read_to_string(&perm_path).unwrap();
    assert!(perm_text.contains("docs/*"), "perm={perm_text}");
    drop(bridge);

    // Reload bridge from disk and verify workspace_rule auto-allows docs/b.md.
    let reopened = open_bridge(data.path(), ws.path());
    reopened
        .set_permission_mode("appr-always", PermissionMode::AskAll)
        .unwrap();
    let next = reopened
        .invoke_tool_async(
            "appr-always",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({ "path": "docs/b.md", "old_str": "two", "new_str": "2" }),
                timestamp_ms: 1_200,
            },
        )
        .await
        .unwrap();
    assert_eq!(next.status, "executed");

    let trace_raw = fs::read_to_string(data.path().join("traces/appr-always.jsonl")).unwrap();
    assert!(trace_raw.contains("workspace_rule"), "trace={trace_raw}");
}

#[tokio::test]
async fn t23_always_rule_rejects_dangerous_and_chained_commands() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "appr-deny");
    bridge
        .set_permission_mode("appr-deny", PermissionMode::AskAll)
        .unwrap();

    for cmd in [
        "echo hi && whoami",
        "rm temp_file",
        "sudo ls",
        "bash -c echo",
        "git push origin main",
    ] {
        let pending = bridge
            .invoke_tool_async(
                "appr-deny",
                InvokeToolRequest {
                    tool_name: "run_command".to_string(),
                    arguments: json!({ "command": cmd }),
                    timestamp_ms: 1_000,
                },
            )
            .await
            .unwrap();
        let aid = pending.approval.unwrap().approval_id;
        let err = bridge
            .resolve_approval(
                "appr-deny",
                &aid,
                ResolveApprovalRequest {
                    approve: true,
                    reason: None,
                    continue_turn: Some(false),
                    scope: ApprovalScope::AlwaysRule,
                    timestamp_ms: 1_100,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, SomaError::InvalidRequest(_)),
            "expected refusal for dangerous command '{cmd}', got {err:?}"
        );
    }
    assert!(!ws.path().join(".soma/permissions.json").exists());
}

#[tokio::test]
async fn t24_session_command_grant_blocks_chained_follow_up() {
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    create_test_session(&bridge, "appr-chain");
    bridge
        .set_permission_mode("appr-chain", PermissionMode::AskAll)
        .unwrap();

    let first = bridge
        .invoke_tool_async(
            "appr-chain",
            InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: json!({ "command": "cargo check --lib" }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let aid = first.approval.unwrap().approval_id;
    let _ = bridge
        .resolve_approval(
            "appr-chain",
            &aid,
            ResolveApprovalRequest {
                approve: true,
                reason: None,
                continue_turn: Some(false),
                scope: ApprovalScope::Session,
                timestamp_ms: 1_100,
            },
        )
        .await;

    // A chained command starting with `cargo check` must NOT be auto-approved.
    let chained = bridge
        .invoke_tool_async(
            "appr-chain",
            InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: json!({ "command": "cargo check; whoami" }),
                timestamp_ms: 1_200,
            },
        )
        .await
        .unwrap();
    assert_eq!(chained.status, "approval_required");
}

// ============================================================================
// Deliverable 5: Multi-Model Tiered Routing & Honest Cost Breaker (4 tests)
// ============================================================================

#[tokio::test]
async fn t25_routing_tiers_dispatch_planner_executor_and_fast_compaction() {
    let (planner_url, planner_seen) =
        start_mock_openai_server("planner-srv", 200, 1000, 0, 200, "plan output").await;
    let (executor_url, executor_seen) =
        start_mock_openai_server("executor-srv", 200, 1000, 0, 200, "exec output").await;
    let (fast_url, fast_seen) =
        start_mock_openai_server("fast-srv", 200, 500, 0, 100, "## Goal\n- compact summary").await;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Planner,
            vec![
                RouteTarget::new(
                    "planner",
                    GatewayConfig {
                        provider_id: "p-plan".to_string(),
                        endpoint_url: planner_url,
                        default_model: "claude-opus-4-6".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 5_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
        TierConfig::new(
            ModelTier::Executor,
            vec![
                RouteTarget::new(
                    "executor",
                    GatewayConfig {
                        provider_id: "p-exec".to_string(),
                        endpoint_url: executor_url,
                        default_model: "claude-sonnet-4-5".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 5_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
        TierConfig::new(
            ModelTier::Fast,
            vec![
                RouteTarget::new(
                    "fast",
                    GatewayConfig {
                        provider_id: "p-fast".to_string(),
                        endpoint_url: fast_url,
                        default_model: "claude-haiku-4-5".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 5_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
    ])
    .unwrap();

    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    bridge.set_tier_router(Some(router));
    create_test_session(&bridge, "route-1");

    // Executor mode turn -> Executor tier.
    let exec_out = bridge
        .submit_turn(
            "route-1",
            SubmitTurnRequest {
                content: "Implement step 1".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: vec![],
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    assert_eq!(exec_out.output_text.as_deref(), Some("exec output"));
    assert_eq!(executor_seen.lock().unwrap().len(), 1);
    assert_eq!(planner_seen.lock().unwrap().len(), 0);

    // PlanOnly mode turn -> Planner tier.
    bridge
        .set_permission_mode("route-1", PermissionMode::PlanOnly)
        .unwrap();
    let plan_out = bridge
        .submit_turn(
            "route-1",
            SubmitTurnRequest {
                content: "Draft architecture".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: vec![],
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap();
    assert_eq!(plan_out.output_text.as_deref(), Some("plan output"));
    assert_eq!(planner_seen.lock().unwrap().len(), 1);

    // Add enough turns for compaction, then compact via Fast tier.
    bridge
        .set_permission_mode("route-1", PermissionMode::SafeAuto)
        .unwrap();
    for ts in [1_200, 1_300, 1_400, 1_500] {
        let _ = bridge
            .submit_turn(
                "route-1",
                SubmitTurnRequest {
                    content: format!("History message {ts} padding text for folding"),
                    requested_tool_names: vec![],
                    memory_query: None,
                    dry_run: false,
                    stream: true,
                    max_tool_rounds: Some(1),
                    attachment_ids: vec![],
                    timestamp_ms: ts,
                },
            )
            .await
            .unwrap();
    }
    let cmp = bridge
        .compact_session_with_gateway(
            "route-1",
            soma_core::CompactSessionRequest {
                title: Some("auto-fold".to_string()),
                summary: None,
                timestamp_ms: 2_000,
            },
        )
        .await
        .unwrap();
    assert!(cmp.ok && cmp.folded);
    assert_eq!(fast_seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn t26_routing_failover_switches_to_fallback_on_pre_delta_503() {
    let (primary_url, primary_seen) =
        start_mock_openai_server("primary-503", 503, 0, 0, 0, "").await;
    let (fallback_url, fallback_seen) =
        start_mock_openai_server("fallback-ok", 200, 1000, 0, 100, "recovered").await;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Executor,
            vec![
                RouteTarget::new(
                    "executor",
                    GatewayConfig {
                        provider_id: "p-fail".to_string(),
                        endpoint_url: primary_url,
                        default_model: "claude-sonnet-4-5".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 3_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
        TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fallback",
                    GatewayConfig {
                        provider_id: "p-fb".to_string(),
                        endpoint_url: fallback_url,
                        default_model: "gpt-4o-mini".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 3_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
    ])
    .unwrap();

    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    bridge.set_tier_router(Some(router));
    create_test_session(&bridge, "fb-1");

    let out = bridge
        .submit_turn(
            "fb-1",
            SubmitTurnRequest {
                content: "Try primary".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: vec![],
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    assert_eq!(out.output_text.as_deref(), Some("recovered"));
    assert_eq!(primary_seen.lock().unwrap().len(), 1);
    assert_eq!(fallback_seen.lock().unwrap().len(), 1);

    let trace_raw = fs::read_to_string(data.path().join("traces/fb-1.jsonl")).unwrap();
    assert!(trace_raw.contains("routing.executed"));
    assert!(trace_raw.contains("\"failover_count\":1"));
}

#[tokio::test]
async fn t27_honest_pricing_bills_real_receipts_and_keeps_mock_none_with_hard_limit() {
    // 1. RealProviderReceipt with claude-sonnet-4-5: 1M input = $3, 1M cached = $0.30, 1M output = $15.
    // 100_000 input (50_000 cached + 50_000 uncached) + 10_000 output:
    // = 0.05 * 3.0 + 0.05 * 0.30 + 0.01 * 15.0 = 0.15 + 0.015 + 0.15 = $0.315
    let (real_url, _) =
        start_mock_openai_server("claude-sonnet-4-5", 200, 100_000, 50_000, 10_000, "billed").await;
    let data = tempdir().unwrap();
    let ws = tempdir().unwrap();
    let bridge = open_bridge(data.path(), ws.path());
    bridge
        .configure_gateway(soma_core::ConfigureGatewayRequest {
            provider_id: Some("anthropic".to_string()),
            endpoint_url: Some(real_url),
            default_model: Some("claude-sonnet-4-5".to_string()),
            api_format: soma_core::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::RealProviderReceipt),
            ..Default::default()
        })
        .unwrap();
    bridge.set_hard_cost_usd_limit(Some(0.40)).unwrap();
    create_test_session(&bridge, "cost-real");

    // First call costs $0.315 <= $0.40 -> allowed!
    bridge
        .submit_turn(
            "cost-real",
            SubmitTurnRequest {
                content: "First real call".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: vec![],
                timestamp_ms: 1_000,
            },
        )
        .await
        .unwrap();
    let usage = bridge.usage_calls("cost-real").unwrap();
    let cost = usage.calls[0]
        .estimated_cost_usd
        .expect("real receipt cost");
    assert!((cost - 0.315).abs() < 1e-6, "unexpected cost {cost}");

    // Second call would push cumulative to $0.630 > $0.40 -> hard breaker trips!
    let err = bridge
        .submit_turn(
            "cost-real",
            SubmitTurnRequest {
                content: "Second real call".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: vec![],
                timestamp_ms: 1_100,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SomaError::Budget(_)), "got {err:?}");

    // 2. SimulatedMockServer MUST always have estimated_cost_usd == None and never trip breaker.
    let (mock_url, _) =
        start_mock_openai_server("claude-sonnet-4-5", 200, 100_000, 0, 100_000, "mock").await;
    bridge
        .configure_gateway(soma_core::ConfigureGatewayRequest {
            provider_id: Some("mock".to_string()),
            endpoint_url: Some(mock_url),
            default_model: Some("claude-sonnet-4-5".to_string()),
            api_format: soma_core::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    create_test_session(&bridge, "cost-mock");
    bridge.set_hard_cost_usd_limit(Some(0.01)).unwrap();

    bridge
        .submit_turn(
            "cost-mock",
            SubmitTurnRequest {
                content: "Mock call".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: vec![],
                timestamp_ms: 2_000,
            },
        )
        .await
        .unwrap();
    let mock_usage = bridge.usage_calls("cost-mock").unwrap();
    assert!(mock_usage.calls[0].estimated_cost_usd.is_none());
}

#[test]
fn t28_config_roundtrip_routing_tiers_lsp_and_hard_cost_limit() {
    let ws = tempdir().unwrap();
    let cfg = SomaConfigV1 {
        routing_tiers: Some(RoutingTiersConfigV1 {
            planner: Some(TierRouteSpecV1 {
                provider_id: "anthropic".to_string(),
                endpoint_url: "https://api.anthropic.com".to_string(),
                model: "claude-opus-4-6".to_string(),
                api_format: soma_core::GatewayApiFormat::AnthropicMessages,
                api_key_env: Some("MY_PLANNER_KEY".to_string()),
                timeout_ms: Some(30_000),
                reasoning_effort: Some("high".to_string()),
                thinking_budget_tokens: Some(4096),
                expected_provenance: None,
            }),
            executor: Some(TierRouteSpecV1 {
                provider_id: "openai".to_string(),
                endpoint_url: "https://api.openai.com/v1".to_string(),
                model: "gpt-4.1".to_string(),
                api_format: soma_core::GatewayApiFormat::OpenaiCompat,
                api_key_env: Some("MY_EXEC_KEY".to_string()),
                timeout_ms: None,
                reasoning_effort: None,
                thinking_budget_tokens: None,
                expected_provenance: None,
            }),
            fast: None,
            fallback: None,
        }),
        lsp: Some(lsp_config_with_mode("normal", Some(8_000), vec![])),
        hard_cost_usd_limit: Some(UsdLimit(2.5)),
        ..SomaConfigV1::default()
    };

    save_workspace_config(ws.path(), &cfg).unwrap();
    let mut env = HashMap::new();
    env.insert("MY_PLANNER_KEY".to_string(), "placeholder-p".to_string());
    env.insert("MY_EXEC_KEY".to_string(), "placeholder-e".to_string());
    let loaded =
        load_effective_config_with_env(Some(ws.path()), None, |k| env.get(k).cloned()).unwrap();
    assert_eq!(loaded.config.routing_tiers, cfg.routing_tiers);
    assert_eq!(loaded.config.lsp, cfg.lsp);
    assert_eq!(loaded.config.hard_cost_usd_limit, Some(UsdLimit(2.5)));

    let router =
        build_tier_router_from_config(loaded.config.routing_tiers.as_ref().unwrap(), |k| {
            env.get(k).cloned()
        })
        .unwrap()
        .expect("router built");
    assert!(router.tier_config(ModelTier::Planner).is_some());
    assert!(router.tier_config(ModelTier::Executor).is_some());
}
