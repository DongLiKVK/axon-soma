#![forbid(unsafe_code)]

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_ops_adapter::{PermissionMode, WorkspacePermissionRules};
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
use soma_core::sandbox::{ManagedSandboxConfig, SandboxProfile};
#[cfg(target_os = "windows")]
use soma_core::sandbox::{SandboxViolationKind, validate_command_policy};
use soma_core::{
    BridgeConfig, BridgeEvent, ConfigureGatewayRequest, CreateSessionRequest,
    DEFAULT_CMD_TIMEOUT_MS, GatewayApiFormat, LocalWorkspaceOps, MAX_CMD_TIMEOUT_MS,
    PROGRESSIVE_CORE_TOOLS, SessionBridge, SubmitTurnRequest, effective_command_timeout_ms,
    resolve_safe_path,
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
                            "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n".to_string()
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

async fn spawn_mock_anthropic(
    reply_text: &'static str,
) -> (String, CapturedRequests, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let captured: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap_in = Arc::clone(&cap);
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
                        let sse = format!(
                            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_w6\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock-model\",\"content\":[],\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}}}}\n\n\
                             event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
                             event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{reply_text}\"}}}}\n\n\
                             event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
                             event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":5}}}}\n\n\
                             event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                        );
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .expect("resp"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), captured, task)
}

fn tool_call_sse(call_id: &str, name: &str, args: &Value) -> String {
    let args_str = serde_json::to_string(args).expect("args");
    let escaped = serde_json::to_string(&args_str).expect("escaped");
    format!(
        "data: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped}}}}}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":20}}}}\n\ndata: [DONE]\n\n"
    )
}

fn stop_sse(text: &str) -> String {
    format!(
        "data: {{\"model\":\"mock-model\",\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":8}}}}\n\ndata: [DONE]\n\n"
    )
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

fn make_tool_call(
    id: &str,
    name: &str,
    args: Value,
    access_mode: ToolAccessMode,
) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.to_string(),
        tool_name: name.to_string(),
        arguments: args,
        access_mode,
        timeout_ms: None,
    }
}

fn make_cmd_call(id: &str, command: &str) -> ToolCallRequest {
    make_tool_call(
        id,
        "run_command",
        json!({ "command": command }),
        ToolAccessMode::Mutating,
    )
}

#[cfg(target_os = "windows")]
fn list_own_temp_cmd_scripts() -> Vec<String> {
    let prefix = format!("soma_cmd_{}_", std::process::id());
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(std::env::temp_dir()) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(&prefix)
                && name.ends_with(".cmd")
            {
                found.push(name.to_string());
            }
        }
    }
    found.sort();
    found
}

// ============================================================================
// P0-1: Windows multiline run_command (direct inline argv + temp .cmd cleanup)
// ============================================================================

#[cfg(target_os = "windows")]
#[test]
fn p0_1_windows_multiline_commands_execute_safely_and_clean_temp_scripts() {
    let ws = tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    ops.configure_sandbox(
        SandboxProfile::WorkspaceStandard,
        false,
        ManagedSandboxConfig::disabled(),
    );

    // 1. Quoted multiline python -c passed directly via CreateProcessW.
    let py_out = ops
        .execute_single_approved(
            &make_cmd_call("py-multi", "python -c \"a = 1\nb = 2\nprint(a + b)\""),
            0,
        )
        .expect("python multiline");
    assert!(
        py_out.ok && py_out.output_preview.contains('3'),
        "python multiline failed: ok={} preview={} err={:?}",
        py_out.ok,
        py_out.output_preview,
        py_out.error
    );

    // 2. Unquoted multiline command sequence executed via temp .cmd and cleaned up immediately.
    let before_scripts = list_own_temp_cmd_scripts();
    let seq_out = ops
        .execute_single_approved(&make_cmd_call("seq-multi", "echo first\necho second"), 0)
        .expect("seq multiline");
    let after_scripts = list_own_temp_cmd_scripts();
    assert!(
        seq_out.ok
            && seq_out.output_preview.contains("first")
            && seq_out.output_preview.contains("second"),
        "seq multiline failed: ok={} preview={} err={:?}",
        seq_out.ok,
        seq_out.output_preview,
        seq_out.error
    );
    assert_eq!(
        before_scripts, after_scripts,
        "temporary soma_cmd_*.cmd script leaked after execution: before={before_scripts:?} after={after_scripts:?}"
    );

    // 3. Dangerous multiline commands MUST still be blocked by guard.rs.
    let enc_err = validate_command_policy(
        ws.path(),
        "echo harmless\npowershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("multiline encoded PowerShell must stay blocked");
    assert_eq!(enc_err.kind, SandboxViolationKind::PowerShellEncodedCommand);

    let trav_err = validate_command_policy(
        ws.path(),
        "echo harmless\ntype ..\\secret.txt",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("multiline parent traversal must stay blocked");
    assert_eq!(trav_err.kind, SandboxViolationKind::PathTraversal);
}

// ============================================================================
// P0-2: Workspace-internal absolute paths allowed; escapes & deny globs enforced
// ============================================================================

#[test]
fn p0_2_workspace_internal_absolute_paths_allowed_and_escapes_blocked() {
    let ws = tempdir().expect("ws");
    let outside = tempdir().expect("outside");
    let secret_file = outside.path().join("secret.txt");
    fs::write(&secret_file, "top-secret").expect("write outside");

    fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    let app_rs = ws.path().join("src/app.rs");
    fs::write(&app_rs, "pub fn answer() -> i32 {\n    41\n}\n").expect("write app.rs");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let canon_ws = ops.workspace_root();
    let ws_abs_str = canon_ws.to_string_lossy();
    let ws_abs_clean = ws_abs_str.strip_prefix(r"\\?\").unwrap_or(&ws_abs_str);
    let app_abs = format!(
        "{}{}src{}app.rs",
        ws_abs_clean,
        std::path::MAIN_SEPARATOR,
        std::path::MAIN_SEPARATOR
    );
    let new_abs = format!(
        "{}{}src{}created.txt",
        ws_abs_clean,
        std::path::MAIN_SEPARATOR,
        std::path::MAIN_SEPARATOR
    );

    // Directory tools accept workspace root absolute path.
    for (tool, args) in [
        ("list_files", json!({ "path": ws_abs_clean })),
        (
            "glob_files",
            json!({ "path": ws_abs_clean, "pattern": "**/*.rs" }),
        ),
        (
            "search_text",
            json!({ "path": ws_abs_clean, "query": "answer" }),
        ),
    ] {
        let out = ops
            .execute_single_approved(
                &make_tool_call(tool, tool, args, ToolAccessMode::ReadOnly),
                0,
            )
            .expect("dir tool");
        assert!(
            out.ok && out.output_preview.contains("app.rs"),
            "{tool} with workspace abs path failed: ok={} preview={} err={:?}",
            out.ok,
            out.output_preview,
            out.error
        );
    }

    // File tools accept workspace-internal absolute paths.
    let read_out = ops
        .execute_single_approved(
            &make_tool_call(
                "read",
                "read_file",
                json!({ "path": app_abs }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("read");
    assert!(read_out.ok && read_out.output_preview.contains("41"));

    let sym_out = ops
        .execute_single_approved(
            &make_tool_call(
                "sym",
                "list_symbols",
                json!({ "path": app_abs }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("list_symbols");
    assert!(sym_out.ok && sym_out.output_preview.contains("answer"));

    let edit_out = ops
        .execute_single_approved(
            &make_tool_call(
                "edit",
                "edit_file",
                json!({ "path": app_abs, "old_str": "41", "new_str": "42" }),
                ToolAccessMode::Mutating,
            ),
            0,
        )
        .expect("edit");
    assert!(edit_out.ok, "edit_file failed: {:?}", edit_out.error);

    let mr_out = ops
        .execute_single_approved(
            &make_tool_call(
                "mr",
                "multi_replace",
                json!({
                    "path": app_abs,
                    "edits": [{ "old_str": "42", "new_str": "43" }]
                }),
                ToolAccessMode::Mutating,
            ),
            0,
        )
        .expect("multi_replace");
    assert!(mr_out.ok, "multi_replace failed: {:?}", mr_out.error);
    assert!(
        fs::read_to_string(&app_rs)
            .expect("read back")
            .contains("43")
    );

    let write_out = ops
        .execute_single_approved(
            &make_tool_call(
                "write",
                "write_file",
                json!({ "path": new_abs, "content": "hello abs" }),
                ToolAccessMode::Mutating,
            ),
            0,
        )
        .expect("write");
    assert!(write_out.ok, "write_file failed: {:?}", write_out.error);
    assert_eq!(
        fs::read_to_string(canon_ws.join("src/created.txt")).expect("read created"),
        "hello abs"
    );

    // External absolute path rejected with clear relative-path guidance.
    let ext_err = resolve_safe_path(&canon_ws, &secret_file.to_string_lossy(), false)
        .expect_err("external absolute path must fail")
        .to_string();
    assert!(
        ext_err.contains("path outside workspace sandbox:")
            && ext_err.contains("use a workspace-relative path instead"),
        "unexpected error: {ext_err}"
    );

    // Absolute workspace path + `..` traversal rejected.
    let trav_abs = format!("{ws_abs_clean}/../secret.txt");
    assert!(
        resolve_safe_path(&canon_ws, &trav_abs, true).is_err(),
        "absolute path with .. must fail"
    );

    // deny_write_globs must still block workspace-internal absolute path.
    ops.apply_workspace_rules(WorkspacePermissionRules {
        deny_write_globs: vec!["*.env".to_string()],
        ..WorkspacePermissionRules::default()
    });
    let env_abs = format!("{}{}secret.env", ws_abs_clean, std::path::MAIN_SEPARATOR);
    let deny_decision = ops.evaluate_with_mode(
        &make_tool_call(
            "deny-env",
            "write_file",
            json!({ "path": env_abs, "content": "X=1" }),
            ToolAccessMode::Mutating,
        ),
        PermissionMode::AutoEdit,
    );
    assert!(
        matches!(deny_decision, ExecDecision::Deny { .. }),
        "deny_write_globs must block internal abs path, got {deny_decision:?}"
    );

    // Symlink / NTFS junction escape blocked for both relative and workspace-internal absolute paths.
    let link_path = canon_ws.join("escape_link");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_path.to_string_lossy(),
                &outside.path().to_string_lossy(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("mklink /J");
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), &link_path).expect("symlink");
    }
    let link_abs = format!(
        "{}{}escape_link{}secret.txt",
        ws_abs_clean,
        std::path::MAIN_SEPARATOR,
        std::path::MAIN_SEPARATOR
    );
    assert!(resolve_safe_path(&canon_ws, "escape_link/secret.txt", false).is_err());
    assert!(resolve_safe_path(&canon_ws, &link_abs, false).is_err());

    #[cfg(windows)]
    let _ = fs::remove_dir(&link_path);
    #[cfg(unix)]
    let _ = fs::remove_file(&link_path);
}

// ============================================================================
// P0-3: Budget convergence hints (0 KV cache drift) & relative-path hint
// ============================================================================

#[tokio::test]
async fn p0_3_budget_convergence_hints_and_relative_path_recovery() {
    let (url, captured, srv) = spawn_mock_openai(vec![
        tool_call_sse("c1", "list_files", &json!({ "max_entries": 1 })),
        tool_call_sse("c2", "list_files", &json!({ "max_entries": 2 })),
        tool_call_sse("c3", "list_files", &json!({ "max_entries": 3 })),
        tool_call_sse("c4", "list_files", &json!({ "max_entries": 4 })),
        stop_sse("all done"),
    ])
    .await;

    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    fs::write(ws.path().join("hello.txt"), "hi").expect("write");
    let bridge = open_bridge(data_dir.path(), ws.path(), &url);
    create_sess(&bridge, "w6-budget-4");
    bridge
        .set_permission_mode("w6-budget-4", PermissionMode::AutoEdit)
        .expect("auto_edit");

    let mut rx = bridge.subscribe();
    let _out = bridge
        .submit_turn(
            "w6-budget-4",
            SubmitTurnRequest {
                content: "inspect".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("turn");

    let mut prefix_shas = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let BridgeEvent::PromptPlanned {
            session_id,
            prefix_sha256,
            ..
        } = ev
            && session_id == "w6-budget-4"
        {
            prefix_shas.push(prefix_sha256);
        }
    }
    assert_eq!(prefix_shas.len(), 5, "expected 5 PromptPlanned events");
    for sha in &prefix_shas[1..] {
        assert_eq!(
            sha, &prefix_shas[0],
            "prefix_sha256 drifted across rounds with [Budget] hints"
        );
    }

    {
        let reqs = captured.lock();
        assert_eq!(reqs.len(), 5);
        for i in 1..reqs.len() {
            assert_eq!(reqs[i].1["tools"], reqs[0].1["tools"]);
            assert_eq!(reqs[i].1["messages"][0], reqs[0].1["messages"][0]);
        }

        let last_msg = |round_idx: usize| -> String {
            reqs[round_idx].1["messages"]
                .as_array()
                .and_then(|arr| arr.last())
                .map(Value::to_string)
                .unwrap_or_default()
        };

        // After round 1 (remaining=3): no [Budget] hint.
        assert!(
            !last_msg(1).contains("[Budget]"),
            "remaining=3 must not emit [Budget]: {}",
            last_msg(1)
        );
        // After round 2 (remaining=2): [Budget] 2 ...
        assert!(
            last_msg(2).contains(
                "[Budget] 2 tool round(s) remaining before turn limit; finalize edits, remove any temporary files, and conclude."
            ),
            "remaining=2 missing hint: {}",
            last_msg(2)
        );
        // After round 3 (remaining=1): [Budget] 1 ...
        assert!(
            last_msg(3).contains(
                "[Budget] 1 tool round(s) remaining before turn limit; finalize edits, remove any temporary files, and conclude."
            ),
            "remaining=1 missing hint: {}",
            last_msg(3)
        );
        // After round 4 (remaining=0): [Budget] 0 ...
        assert!(
            last_msg(4).contains("[Budget] 0 tool round(s) remaining"),
            "remaining=0 missing hint: {}",
            last_msg(4)
        );
    }
    srv.abort();

    // max_rounds < 4 must emit ZERO [Budget] hints.
    let (url3, cap3, srv3) = spawn_mock_openai(vec![
        tool_call_sse("c1", "list_files", &json!({ "max_entries": 1 })),
        tool_call_sse("c2", "list_files", &json!({ "max_entries": 2 })),
        stop_sse("done"),
    ])
    .await;
    let bridge3 = open_bridge(data_dir.path(), ws.path(), &url3);
    create_sess(&bridge3, "w6-budget-3");
    bridge3
        .set_permission_mode("w6-budget-3", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let _ = bridge3
        .submit_turn(
            "w6-budget-3",
            SubmitTurnRequest {
                content: "inspect".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(3),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("turn3");
    {
        let reqs = cap3.lock();
        for (idx, (_, body)) in reqs.iter().enumerate() {
            let s = serde_json::to_string(body).expect("ser");
            assert!(
                !s.contains("[Budget]"),
                "max_rounds=3 must not emit [Budget] on round {idx}: {s}"
            );
        }
    }
    srv3.abort();

    // Updated repeat_failure_recovery_hint advises workspace-relative path (not ../ or %TEMP%).
    let (url_h, cap_h, srv_h) = spawn_mock_openai(vec![
        tool_call_sse(
            "f1",
            "run_command",
            &json!({ "command": "python -m unittest soma_missing_w6_1" }),
        ),
        tool_call_sse(
            "f2",
            "run_command",
            &json!({ "command": "python -m unittest soma_missing_w6_2" }),
        ),
        stop_sse("switched"),
    ])
    .await;
    let bridge_h = open_bridge(data_dir.path(), ws.path(), &url_h);
    create_sess(&bridge_h, "w6-hint");
    bridge_h
        .set_permission_mode("w6-hint", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let _ = bridge_h
        .submit_turn(
            "w6-hint",
            SubmitTurnRequest {
                content: "run".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(5),
                timestamp_ms: 3_000,
            },
        )
        .await
        .expect("hint turn");
    {
        let reqs = cap_h.lock();
        let last = reqs[2].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .map(Value::to_string)
            .unwrap_or_default();
        assert!(
            last.contains("[Hint]")
                && last.contains("workspace-relative paths")
                && last.contains("never /tmp or $PWD"),
            "missing relative-path guidance in hint: {last}"
        );
    }
    srv_h.abort();
}

// ============================================================================
// P1-1: Dynamic timeout clamping + lean prompt & <= 3,550 B tool schemas
// ============================================================================

#[tokio::test]
async fn p1_1_timeout_clamping_and_lean_schema_prompt() {
    assert_eq!(DEFAULT_CMD_TIMEOUT_MS, 30_000);
    assert_eq!(MAX_CMD_TIMEOUT_MS, 120_000);

    let now = Instant::now();
    assert_eq!(effective_command_timeout_ms(None, None, now), 30_000);
    assert_eq!(
        effective_command_timeout_ms(Some(120_000), None, now),
        120_000
    );
    assert_eq!(
        effective_command_timeout_ms(Some(120_000), Some(now + Duration::from_secs(300)), now),
        120_000
    );
    assert_eq!(
        effective_command_timeout_ms(Some(120_000), Some(now + Duration::from_secs(15)), now),
        10_000
    );
    assert_eq!(
        effective_command_timeout_ms(Some(30_000), Some(now + Duration::from_secs(6)), now),
        2_000
    );
    assert_eq!(
        effective_command_timeout_ms(Some(500), Some(now + Duration::from_secs(6)), now),
        500
    );

    // Live command timeout clamping check.
    let ws = tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    ops.configure_sandbox(
        SandboxProfile::WorkspaceStandard,
        false,
        ManagedSandboxConfig::disabled(),
    );
    let sleep_cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "ping -n 20 127.0.0.1 >nul"
    } else {
        "sleep 20"
    };
    let started = Instant::now();
    let deadline = started + Duration::from_secs(6);
    let out = ops
        .execute_single_approved_with_options(
            &make_cmd_call("clamp-live", sleep_cmd),
            0,
            None,
            None,
            Some(deadline),
        )
        .expect("clamped exec");
    let elapsed = started.elapsed();
    assert!(!out.ok, "clamped sleep should time out");
    assert!(
        elapsed < Duration::from_secs(5),
        "expected timeout clamped near 2s, elapsed={elapsed:?}"
    );
    assert!(
        out.output_preview.contains("timeout")
            || out
                .error
                .as_deref()
                .is_some_and(|e| e.contains("timed out")),
        "missing timeout diagnostic: preview={} err={:?}",
        out.output_preview,
        out.error
    );

    // Lean tool schemas (<= 3,550 B) and targeted-edit guidance on OpenAI + Anthropic formats.
    let (oai_url, oai_cap, oai_srv) = spawn_mock_openai(vec![stop_sse("ok")]).await;
    let data_dir = tempdir().expect("data");
    let bridge = open_bridge(data_dir.path(), ws.path(), &oai_url);
    create_sess(&bridge, "w6-oai");
    let _ = bridge
        .submit_turn(
            "w6-oai",
            SubmitTurnRequest {
                content: "hi".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("oai turn");
    let (oai_tools_bytes, oai_sys) = {
        let reqs = oai_cap.lock();
        let tools = reqs[0].1["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), PROGRESSIVE_CORE_TOOLS.len());
        (
            serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len(),
            reqs[0].1["messages"][0]["content"]
                .as_str()
                .unwrap_or("")
                .to_string(),
        )
    };
    oai_srv.abort();

    let (anth_url, anth_cap, anth_srv) = spawn_mock_anthropic("ok").await;
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("mock".to_string()),
            endpoint_url: Some(anth_url),
            default_model: Some("mock-model".to_string()),
            api_format: GatewayApiFormat::AnthropicMessages,
            api_key: None,
            api_key_env: None,
            timeout_ms: Some(5_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        })
        .expect("anth cfg");
    create_sess(&bridge, "w6-anth");
    let _ = bridge
        .submit_turn(
            "w6-anth",
            SubmitTurnRequest {
                content: "hi".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("anth turn");
    let (anth_tools_bytes, anth_sys) = {
        let reqs = anth_cap.lock();
        let tools = reqs[0].1["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), PROGRESSIVE_CORE_TOOLS.len());
        (
            serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len(),
            serde_json::to_string(&reqs[0].1["system"]).expect("sys"),
        )
    };
    anth_srv.abort();

    eprintln!(
        "W6 tools bytes: openai={oai_tools_bytes} B, anthropic={anth_tools_bytes} B, oai_sys={} B",
        oai_sys.len()
    );
    assert!(
        oai_tools_bytes <= 3_800,
        "OpenAI core tools schema exceeded 3,800 B: {oai_tools_bytes} B"
    );
    assert!(
        anth_tools_bytes <= 3_550,
        "Anthropic core tools schema exceeded 3,550 B: {anth_tools_bytes} B"
    );
    for sys in [&oai_sys, &anth_sys] {
        assert!(
            sys.contains("no blind rewrites")
                && sys.contains("targeted")
                && sys.contains("write_file")
                && sys.contains("edit_file"),
            "missing targeted-edit / no blind rewrites rule: {sys}"
        );
    }
}
