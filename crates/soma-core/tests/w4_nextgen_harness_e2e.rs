#![forbid(unsafe_code)]

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_ops_adapter::{PermissionMode, RuleBasedExecutorPolicy, ToolDirectory};
use axon_protocol::{ExecDecision, ToolAccessMode, ToolCallRequest, UsageProvenance};
use http::header::CONTENT_TYPE;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::config::ToolLoadingMode;
use soma_core::headless::{
    HeadlessOutputFormat, HeadlessRunArgs, execute_headless_run_with_env_and_stdin,
};
use soma_core::sandbox::{ManagedSandboxConfig, SandboxProfile};
use soma_core::{
    BridgeConfig, COMMAND_SEARCH_INLINE_BUDGET, CreateSessionRequest, InvokeToolRequest,
    LocalWorkspaceOps, LspConfigV1, LspServerOverride, PROGRESSIVE_CORE_TOOLS,
    READ_FILE_INLINE_BUDGET, SessionBridge, SubmitTurnRequest, inline_budget_for_tool,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

type CapturedRequests = Arc<Mutex<Vec<(String, Value)>>>;

async fn spawn_mock_openai(
    replies: Vec<String>,
) -> (String, CapturedRequests, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let captured: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);
    let replies = Arc::new(replies);
    let idx = Arc::new(AtomicUsize::new(0));

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            let reps = Arc::clone(&replies);
            let i = Arc::clone(&idx);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap_in = Arc::clone(&cap);
                    let reps_in = Arc::clone(&reps);
                    let idx_in = Arc::clone(&i);
                    async move {
                        let path = req.uri().path().to_string();
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        cap_in.lock().push((path, val));
                        let k = idx_in.fetch_add(1, Ordering::SeqCst);
                        let body = reps_in.get(k).cloned().unwrap_or_else(|| {
                            "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n".to_string()
                        });
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(body)))
                                .expect("resp"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}/v1"), captured, task)
}

async fn spawn_mock_sandbox_daemon_401() -> (
    String,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let probe_hits = Arc::new(AtomicUsize::new(0));
    let exec_hits = Arc::new(AtomicUsize::new(0));
    let p_srv = Arc::clone(&probe_hits);
    let e_srv = Arc::clone(&exec_hits);

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let p_in = Arc::clone(&p_srv);
            let e_in = Arc::clone(&e_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let p = Arc::clone(&p_in);
                    let e = Arc::clone(&e_in);
                    async move {
                        let path = req.uri().path().to_string();
                        let _ = req.into_body().collect().await;
                        if path == "/api/sandbox/probe" {
                            p.fetch_add(1, Ordering::SeqCst);
                            let body = json!({
                                "ok": true,
                                "kernel_enforced": true,
                                "backend": "axon_lpac_job"
                            })
                            .to_string();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .expect("resp"),
                            )
                        } else if path == "/api/sandbox/exec" {
                            e.fetch_add(1, Ordering::SeqCst);
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(r#"{"error":"unauthorized"}"#)))
                                    .expect("resp"),
                            )
                        } else {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Full::new(Bytes::new()))
                                    .expect("resp"),
                            )
                        }
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), probe_hits, exec_hits, task)
}

fn open_bridge(data_dir: &std::path::Path, ws: &std::path::Path, endpoint: &str) -> SessionBridge {
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(ws.to_path_buf()),
        gateway: Some(GatewayConfig {
            provider_id: "mock".to_string(),
            endpoint_url: endpoint.to_string(),
            default_model: "mock-model".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 5_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        }),
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge");
    bridge.set_tool_loading_mode(ToolLoadingMode::Progressive);
    bridge
}

fn create_sess(bridge: &SessionBridge, id: &str) {
    bridge
        .create_session(CreateSessionRequest {
            session_id: id.to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock".to_string(),
            timestamp_ms: 1_000,
        })
        .expect("create session");
}

fn tool_call_sse(call_id: &str, name: &str, args: &Value) -> String {
    let args_str = serde_json::to_string(args).expect("args");
    let escaped = serde_json::to_string(&args_str).expect("escaped");
    format!(
        "data: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped}}}}}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":20}}}}\n\ndata: [DONE]\n\n"
    )
}

// ============================================================================
// P0-1: --no-engine skips daemon sandbox & 401 fallback vs strict fail-closed
// ============================================================================

#[cfg(target_os = "windows")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_1_workspace_standard_degrades_on_401_while_strict_fails_closed() {
    let (daemon_url, _probe_hits, exec_hits, srv) = spawn_mock_sandbox_daemon_401().await;
    let ws = tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let managed = ManagedSandboxConfig {
        daemon_endpoint: Some(daemon_url.clone()),
        auth_token: None,
        helper_path: None,
        allow_container_fallback: false,
        container_image: "alpine:3.20".to_string(),
        limits: Default::default(),
        disable_implicit_helper_discovery: true,
        disable_container_probe: true,
    };

    // 1. WorkspaceStandard degrades gracefully to local execution with honest degraded_reason.
    ops.configure_sandbox(SandboxProfile::WorkspaceStandard, true, managed.clone());
    let out = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "c-401-std".to_string(),
                tool_name: "run_command".to_string(),
                arguments: json!({ "command": "echo soma_fallback_ok" }),
                access_mode: ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            0,
        )
        .expect("exec");
    assert!(out.ok, "expected fallback ok, err={:?}", out.error);
    assert!(
        out.output_preview.contains("soma_fallback_ok"),
        "preview={}",
        out.output_preview
    );
    let reason = out
        .sandbox_probe
        .and_then(|p| p.degraded_reason)
        .expect("degraded_reason must be populated");
    assert!(reason.contains("401"), "reason={reason}");
    assert!(exec_hits.load(Ordering::SeqCst) >= 1);

    // 2. WorkspaceStrict with fail_closed=true MUST refuse to degrade.
    ops.configure_sandbox(SandboxProfile::WorkspaceStrict, true, managed);
    let strict_out = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "c-401-strict".to_string(),
                tool_name: "run_command".to_string(),
                arguments: json!({ "command": "echo should_not_run" }),
                access_mode: ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            0,
        )
        .expect("exec");
    assert!(!strict_out.ok, "WorkspaceStrict must fail closed on 401");
    assert!(
        strict_out
            .error
            .as_deref()
            .unwrap_or("")
            .contains("HTTP 401"),
        "err={:?}",
        strict_out.error
    );

    srv.abort();
}

#[tokio::test]
async fn p0_1_headless_no_engine_never_hits_sandbox_daemon() {
    let (daemon_url, probe_hits, exec_hits, daemon_srv) = spawn_mock_sandbox_daemon_401().await;
    let (llm_url, _cap, llm_srv) = spawn_mock_openai(vec![
        tool_call_sse(
            "call_cmd_1",
            "run_command",
            &json!({ "command": "git status" }),
        ),
        "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n".to_string(),
    ])
    .await;

    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let report = execute_headless_run_with_env_and_stdin(
        HeadlessRunArgs {
            prompt: Some("check git".to_string()),
            prompt_file: None,
            workspace: Some(ws.path().to_path_buf()),
            data_dir: data_dir.path().to_path_buf(),
            session: Some("no-eng-s".to_string()),
            permission_mode: Some("auto_edit".to_string()),
            model: Some("mock-model".to_string()),
            max_rounds: Some(4),
            timeout_secs: Some(20),
            output_format: HeadlessOutputFormat::Json,
            no_engine: true,
            continue_latest: false,
            resume: None,
            worktree: None,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            max_budget_usd: None,
            json_schema: None,
        },
        None,
        None,
        |k| match k {
            "SOMA_ENDPOINT_URL" => Some(llm_url.clone()),
            "SOMA_MODEL" => Some("mock-model".to_string()),
            "SOMA_PROVIDER_ID" => Some("mock".to_string()),
            "SOMA_SANDBOX_ENDPOINT_URL" => Some(daemon_url.clone()),
            _ => None,
        },
    )
    .await;

    assert!(report.ok, "report error: {:?}", report.error);
    assert_eq!(probe_hits.load(Ordering::SeqCst), 0);
    assert_eq!(exec_hits.load(Ordering::SeqCst), 0);

    daemon_srv.abort();
    llm_srv.abort();
}

// ============================================================================
// P0-1 #2: AutoEdit permissions (multi_replace + safe test commands)
// ============================================================================

#[test]
fn p0_1_auto_edit_allows_multi_replace_and_safe_tests_but_blocks_dangerous() {
    let policy = RuleBasedExecutorPolicy::default();
    let mk_cmd = |cmd: &str| ToolCallRequest {
        call_id: "c".to_string(),
        tool_name: "run_command".to_string(),
        arguments: json!({ "command": cmd }),
        access_mode: ToolAccessMode::Mutating,
        timeout_ms: None,
    };

    // Allowed under AutoEdit
    for tool in ["edit_file", "write_file", "multi_replace"] {
        let dec = policy.evaluate_with_mode(
            &ToolCallRequest {
                call_id: "c".to_string(),
                tool_name: tool.to_string(),
                arguments: json!({ "path": "src/app.py" }),
                access_mode: ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            PermissionMode::AutoEdit,
        );
        assert!(
            matches!(dec, ExecDecision::Allow { .. }),
            "expected Allow for {tool}, got {dec:?}"
        );
    }

    for safe_cmd in [
        "pytest tests/",
        "python -m unittest discover",
        "cargo test --lib",
        "node --test",
        "git status",
    ] {
        let dec = policy.evaluate_with_mode(&mk_cmd(safe_cmd), PermissionMode::AutoEdit);
        assert!(
            matches!(dec, ExecDecision::Allow { .. }),
            "expected Allow for '{safe_cmd}', got {dec:?}"
        );
    }

    // Still blocked / requires approval under AutoEdit
    for unsafe_cmd in [
        "rm -rf tmp",
        "curl https://example.com",
        "python -c \"print(1)\"",
        "echo hi > out.txt",
        "git push --force",
    ] {
        let dec = policy.evaluate_with_mode(&mk_cmd(unsafe_cmd), PermissionMode::AutoEdit);
        assert!(
            !matches!(dec, ExecDecision::Allow { .. }),
            "expected non-Allow for '{unsafe_cmd}', got {dec:?}"
        );
    }
}

// ============================================================================
// P0-2: Tiered inline budgets + line-boundary + Head+Tail truncation
// ============================================================================

#[test]
fn p0_2_read_file_24kb_line_boundary_and_run_command_head_tail() {
    assert_eq!(inline_budget_for_tool("read_file"), READ_FILE_INLINE_BUDGET);
    assert_eq!(
        inline_budget_for_tool("run_command"),
        COMMAND_SEARCH_INLINE_BUDGET
    );
    assert_eq!(
        inline_budget_for_tool("search_text"),
        COMMAND_SEARCH_INLINE_BUDGET
    );
    assert_eq!(
        inline_budget_for_tool("glob_files"),
        COMMAND_SEARCH_INLINE_BUDGET
    );

    let ws = tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    ops.configure_sandbox(SandboxProfile::Off, false, ManagedSandboxConfig::disabled());

    // 1. ~18 KB, 520-line file fits completely inside 24 KB read_file inline budget.
    let mid_file: String = (1..=520)
        .map(|i| format!("let value_{i:04} = \"medium_line_payload\";"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(ws.path().join("mid.rs"), format!("{mid_file}\n")).expect("write mid");
    let mid_out = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "rd-mid".to_string(),
                tool_name: "read_file".to_string(),
                arguments: json!({ "path": "mid.rs" }),
                access_mode: ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            0,
        )
        .expect("read mid");
    assert!(mid_out.ok);
    assert!(mid_out.offloaded_handle.is_none());
    assert!(mid_out.output_preview.contains("L520:"));

    // 2. ~62 KB file exceeds 48 KB and must truncate cleanly on a line boundary (never mid-word).
    let big_file: String = (1..=950)
        .map(|i| format!("line_{i:04}_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789_ENDMARK"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(ws.path().join("big.txt"), format!("{big_file}\n")).expect("write big");
    let big_out = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "rd-big".to_string(),
                tool_name: "read_file".to_string(),
                arguments: json!({ "path": "big.txt" }),
                access_mode: ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            0,
        )
        .expect("read big");
    assert!(big_out.ok);
    assert!(big_out.offloaded_handle.is_some());
    assert!(big_out.output_preview.len() <= READ_FILE_INLINE_BUDGET);
    let last_content_line = big_out
        .output_preview
        .lines()
        .rev()
        .find(|l| !l.starts_with("... ["))
        .expect("content line");
    assert!(
        last_content_line.ends_with("ENDMARK"),
        "expected clean line boundary cut, got: {last_content_line}"
    );

    // 3. run_command > 45 KB preserves BOTH head sentinel and tail error sentinel inside 32 KB.
    let mut long_log = String::from("HEAD_SENTINEL_START\n");
    for i in 1..=700 {
        long_log.push_str(&format!(
            "verbose_log_row_{i:04}_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"
        ));
    }
    long_log.push_str("TAIL_ERROR_STACKTRACE: AssertionError at test_foo.py:42\n");
    fs::write(ws.path().join("big.log"), &long_log).expect("write log");

    let dump_cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "type big.log"
    } else {
        "cat big.log"
    };
    let cmd_out = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "cmd-ht".to_string(),
                tool_name: "run_command".to_string(),
                arguments: json!({ "command": dump_cmd }),
                access_mode: ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            0,
        )
        .expect("cmd");
    assert!(cmd_out.ok);
    assert!(cmd_out.offloaded_handle.is_some());
    assert!(cmd_out.output_preview.len() <= COMMAND_SEARCH_INLINE_BUDGET);
    assert!(cmd_out.output_preview.contains("HEAD_SENTINEL_START"));
    assert!(
        cmd_out
            .output_preview
            .contains("TAIL_ERROR_STACKTRACE: AssertionError at test_foo.py:42")
    );
    assert!(cmd_out.output_preview.contains("omitted"));
}

// ============================================================================
// P0-3: search_tools tokenized ranking, fallback catalog, & zero KV invalidation
// ============================================================================

#[tokio::test]
async fn p0_3_search_tools_fallback_catalog_and_zero_kv_invalidation_via_invoke_tool() {
    let ws = tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // Multi-word query that previously returned empty list must rank `lsp_diagnostics` first.
    let hits = ops
        .search_tools("lsp diagnostics syntax check python")
        .expect("search");
    assert!(!hits.is_empty(), "expected multi-word search hits");
    assert_eq!(hits[0].name, "lsp_diagnostics");

    let (url, captured, srv) = spawn_mock_openai(vec![
        tool_call_sse(
            "c_load",
            "load_tools",
            &json!({ "names": ["lsp_diagnostics", "git_status"] }),
        ),
        tool_call_sse(
            "c_inv",
            "invoke_tool",
            &json!({ "name": "git_status", "arguments": {} }),
        ),
        "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n".to_string(),
    ])
    .await;

    let data_dir = tempdir().expect("data");
    let bridge = open_bridge(data_dir.path(), ws.path(), &url);
    create_sess(&bridge, "kv-s");

    // Zero-hit query falls back to compact extended tool catalog.
    let miss = bridge
        .invoke_tool(
            "kv-s",
            InvokeToolRequest {
                tool_name: "load_tools".to_string(),
                arguments: json!({ "query": "zzzz_nonexistent_xyz" }),
                timestamp_ms: 1_001,
            },
        )
        .expect("miss load_tools");
    let miss_json: Value = serde_json::from_str(
        miss.result.expect("res").output["preview"]
            .as_str()
            .unwrap(),
    )
    .expect("json");
    assert_eq!(miss_json["fallback_catalog"], json!(true));
    assert!(
        !miss_json["catalog"].as_array().expect("catalog").is_empty(),
        "fallback catalog must list available extended tools"
    );

    // Multi-round turn: load_tools -> invoke_tool(git_status). Top-level tools[] and system prompt MUST stay 100% byte-identical!
    let outcome = bridge
        .submit_turn(
            "kv-s",
            SubmitTurnRequest {
                content: "load tools and check git".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(5),
                attachment_ids: Vec::new(),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("turn");
    assert_eq!(outcome.output_text.as_deref(), Some("done"));

    let caps = captured.lock().clone();
    assert_eq!(caps.len(), 3);
    assert_eq!(
        serde_json::to_vec(&caps[0].1["tools"]).unwrap(),
        serde_json::to_vec(&caps[1].1["tools"]).unwrap(),
        "Round 0 and Round 1 tools[] must be 100% byte-identical"
    );
    assert_eq!(
        serde_json::to_vec(&caps[1].1["tools"]).unwrap(),
        serde_json::to_vec(&caps[2].1["tools"]).unwrap()
    );
    // System message includes static OS/Shell/Workspace environment block and never changes.
    let sys0 = caps[0].1["messages"][0]["content"].as_str().expect("sys0");
    let sys1 = caps[1].1["messages"][0]["content"].as_str().expect("sys1");
    assert_eq!(sys0, sys1);
    assert!(sys0.contains("OS: "));
    assert!(sys0.contains("Shell: "));
    assert!(sys0.contains("Workspace: "));

    // Security: invoke_tool CANNOT bypass policy for dangerous commands.
    let deny = bridge.invoke_tool(
        "kv-s",
        InvokeToolRequest {
            tool_name: "invoke_tool".to_string(),
            arguments: json!({
                "name": "run_command",
                "arguments": { "command": "rm -rf /" }
            }),
            timestamp_ms: 2_500,
        },
    );
    assert!(
        deny.is_err() || deny.as_ref().is_ok_and(|r| r.status != "executed"),
        "invoke_tool must never bypass command safety policy: {deny:?}"
    );

    // Budget guard: Round 1 system prompt + tools schema bytes < 8,500 bytes (8.5 KB).
    let sys_bytes = sys0.len();
    let tools_bytes = serde_json::to_vec(&caps[0].1["tools"]).unwrap().len();
    let total_r1_bytes = sys_bytes + tools_bytes;
    eprintln!(
        "W4-A Round-1 budget: system={sys_bytes}B + tools={tools_bytes}B = {total_r1_bytes}B ({:.2} KB)",
        total_r1_bytes as f64 / 1024.0
    );
    assert!(
        total_r1_bytes < 8_500,
        "Round-1 system+tools exceeded 8.5 KB budget: {total_r1_bytes}B"
    );

    srv.abort();
}

// ============================================================================
// P1-1: edit_file context echo, CRLF preservation, closest-line error, .soma/ filter
// ============================================================================

#[test]
fn p1_1_edit_file_context_echo_crlf_and_soma_dir_filtering() {
    let ws = tempdir().expect("ws");
    fs::create_dir_all(ws.path().join(".soma")).expect("mkdir .soma");
    fs::write(ws.path().join(".soma/permissions.json"), "{}\n").expect("write perm");
    fs::write(
        ws.path().join("sample.txt"),
        "l1\r\nl2\r\nl3\r\ntarget_value = 1\r\nl5\r\nl6\r\nl7\r\n",
    )
    .expect("write crlf");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // 1. Default list_files & glob_files hide .soma/
    let listed = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "lf".to_string(),
                tool_name: "list_files".to_string(),
                arguments: json!({}),
                access_mode: ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            0,
        )
        .expect("list_files");
    assert!(!listed.output_preview.contains(".soma"));
    assert!(listed.output_preview.contains("sample.txt"));

    let globbed = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "gf".to_string(),
                tool_name: "glob_files".to_string(),
                arguments: json!({ "pattern": "**/*" }),
                access_mode: ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            0,
        )
        .expect("glob_files");
    assert!(!globbed.output_preview.contains(".soma"));

    // Explicit .soma path reveals it.
    let explicit_soma = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "lf-s".to_string(),
                tool_name: "list_files".to_string(),
                arguments: json!({ "path": ".soma" }),
                access_mode: ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            0,
        )
        .expect("list_files .soma");
    assert!(explicit_soma.output_preview.contains("permissions.json"));

    // 2. edit_file matches LF old_str against CRLF file, preserves CRLF, and echoes ±3 context lines.
    let edited = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "ef".to_string(),
                tool_name: "edit_file".to_string(),
                arguments: json!({
                    "path": "sample.txt",
                    "old_str": "target_value = 1",
                    "new_str": "target_value = 2"
                }),
                access_mode: ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            0,
        )
        .expect("edit_file");
    assert!(edited.ok, "err={:?}", edited.error);
    assert!(
        edited
            .output_preview
            .contains("Applied 1 edit(s) to sample.txt")
    );
    assert!(edited.output_preview.contains("L4: target_value = 2"));
    assert!(edited.output_preview.contains("L1: l1"));
    assert!(edited.output_preview.contains("L7: l7"));
    let disk_after = fs::read_to_string(ws.path().join("sample.txt")).expect("read");
    assert!(disk_after.contains("target_value = 2\r\n"));

    // 3. Missing old_str reports closest candidate line number & snippet.
    let miss = ops
        .execute_single_approved(
            &ToolCallRequest {
                call_id: "ef-miss".to_string(),
                tool_name: "edit_file".to_string(),
                arguments: json!({
                    "path": "sample.txt",
                    "old_str": "target_value = 999",
                    "new_str": "target_value = 3"
                }),
                access_mode: ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            0,
        )
        .expect("edit_file miss");
    assert!(!miss.ok);
    let err_msg = miss.error.unwrap_or_default();
    assert!(err_msg.contains("Closest match hint: L4"), "err={err_msg}");
}

// ============================================================================
// P1-2: Post-edit incremental LSP diagnostics (0 errors -> 0 bytes, missing -> fast silent)
// ============================================================================

#[tokio::test]
async fn p1_2_post_edit_lsp_silent_when_clean_or_missing() {
    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    fs::write(ws.path().join("notes.txt"), "hello world\n").expect("write");

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge");
    // Explicit bogus server returning missing binary -> must skip silently and quickly.
    bridge.update_lsp_config(LspConfigV1 {
        enabled: true,
        post_edit_diagnostics: true,
        request_timeout_ms: Some(500),
        servers: [(
            "rust".to_string(),
            LspServerOverride {
                command: "soma-nonexistent-lsp-binary-xyz".to_string(),
                args: vec![],
                env_keys: vec![],
                enabled: true,
                timeout_ms: Some(500),
            },
        )]
        .into_iter()
        .collect(),
    });
    create_sess(&bridge, "lsp-clean");
    bridge
        .set_permission_mode("lsp-clean", PermissionMode::AutoEdit)
        .expect("mode");

    fs::write(ws.path().join("ok.rs"), "fn main() {}\n").expect("write rs");
    let started = Instant::now();
    let resp = bridge
        .invoke_tool_async(
            "lsp-clean",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({
                    "path": "ok.rs",
                    "old_str": "fn main() {}",
                    "new_str": "fn main() { let _x = 1; }"
                }),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("edit");
    assert_eq!(resp.status, "executed");
    let preview = resp.result.expect("res").output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!preview.contains("<lsp_diagnostics>"), "preview={preview}");
    assert!(
        started.elapsed().as_millis() < 2_000,
        "missing LSP must skip quickly"
    );
    assert_eq!(PROGRESSIVE_CORE_TOOLS.len(), 11);
}
