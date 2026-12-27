#![forbid(unsafe_code)]

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_ops_adapter::PermissionMode;
use axon_protocol::{ToolAccessMode, ToolCallRequest, UsageProvenance};
use http::{Request, Response, StatusCode, header::CONTENT_TYPE};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::config::ToolLoadingMode;
use soma_core::{
    BridgeConfig, BridgeEvent, CreateSessionRequest, LocalWorkspaceOps,
    MAX_READ_FILE_BATCH_INLINE_BUDGET, READ_FILE_INLINE_BUDGET, SessionBridge, SubmitTurnRequest,
    ToolExecutionOutput, inline_budget_for_call, inline_budget_for_tool,
    scan_large_workspace_skeleton, scan_small_workspace_snapshot,
};
use std::{
    convert::Infallible,
    fs,
    path::Path,
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
};
use tempfile::tempdir;
use tokio::net::TcpListener;

type Cap = Arc<Mutex<Vec<Value>>>;

fn call_req(id: &str, name: &str, args: Value, mode: ToolAccessMode) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.into(),
        tool_name: name.into(),
        arguments: args,
        access_mode: mode,
        timeout_ms: None,
    }
}

fn edit(ops: &LocalWorkspaceOps, id: &str, args: Value) -> ToolExecutionOutput {
    ops.execute_single_approved(
        &call_req(id, "edit_file", args, ToolAccessMode::Mutating),
        0,
    )
    .expect("edit")
}

fn stop_sse(text: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({ "model": "deepseek-chat", "choices": [{ "delta": { "content": text }, "finish_reason": "stop" }], "usage": { "prompt_tokens": 50, "completion_tokens": 8 } })
    )
}

fn tc_sse(id: &str, name: &str, args: Value) -> String {
    let esc = serde_json::to_string(&args.to_string()).expect("esc");
    format!(
        "data: {{\"id\":\"1\",\"model\":\"deepseek-chat\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{esc}}}}}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"1\",\"model\":\"deepseek-chat\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":50,\"completion_tokens\":12}}}}\n\ndata: [DONE]\n\n"
    )
}

async fn mock_openai(replies: Vec<String>) -> (String, Cap, tokio::task::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().expect("addr");
    let (cap, reps, idx) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(replies),
        Arc::new(AtomicUsize::new(0)),
    );
    let (c0, r0, i0) = (Arc::clone(&cap), Arc::clone(&reps), Arc::clone(&idx));
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = l.accept().await {
            let (c1, r1, i1) = (Arc::clone(&c0), Arc::clone(&r0), Arc::clone(&i0));
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (c2, r2, i2) = (Arc::clone(&c1), Arc::clone(&r1), Arc::clone(&i1));
                    async move {
                        let b = req
                            .into_body()
                            .collect()
                            .await
                            .map(|x| x.to_bytes())
                            .unwrap_or_default();
                        c2.lock()
                            .push(serde_json::from_slice(&b).unwrap_or(Value::Null));
                        let body = r2
                            .get(i2.fetch_add(1, Ordering::SeqCst))
                            .cloned()
                            .unwrap_or_else(|| stop_sse("done"));
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(body)))
                                .expect("resp"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    (format!("http://{addr}/v1"), cap, task)
}

async fn run_turn(
    ws: &Path,
    sid: &str,
    mode: ToolLoadingMode,
    allow_cmd: bool,
    prompt: &str,
    max_r: usize,
    replies: Vec<String>,
) -> (Vec<Value>, Vec<BridgeEvent>) {
    if allow_cmd {
        fs::create_dir_all(ws.join(".soma")).expect("soma");
        fs::write(
            ws.join(".soma/permissions.json"),
            json!({ "allow_tools": ["edit_file", "write_file", "run_command", "remove_file"] })
                .to_string(),
        )
        .expect("perm");
    }
    let data = tempdir().expect("data");
    let (url, cap, srv) = mock_openai(replies).await;
    let gw = GatewayConfig {
        provider_id: "mock-openai".into(),
        endpoint_url: url,
        default_model: "deepseek-chat".into(),
        auth: ProviderAuth::None,
        timeout_ms: 15_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    };
    let b = SessionBridge::open_without_env_discovery(BridgeConfig {
        data_dir: data.path().into(),
        workspace_root: Some(ws.into()),
        gateway: Some(gw),
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open");
    b.set_tool_loading_mode(mode);
    b.create_session(CreateSessionRequest {
        session_id: sid.into(),
        model_id: "deepseek-chat".into(),
        provider_id: "mock-openai".into(),
        timestamp_ms: 1_000,
    })
    .expect("sess");
    b.set_permission_mode(sid, PermissionMode::AutoEdit)
        .expect("auto");
    let mut rx = b.subscribe();
    b.submit_turn(
        sid,
        SubmitTurnRequest {
            content: prompt.into(),
            attachment_ids: vec![],
            requested_tool_names: vec![],
            memory_query: None,
            dry_run: false,
            stream: true,
            max_tool_rounds: Some(max_r),
            timestamp_ms: 2_000,
        },
    )
    .await
    .expect("turn");
    let mut evs = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        evs.push(ev);
    }
    srv.abort();
    (cap.lock().clone(), evs)
}

fn write_padded_files(root: &Path, prefix: &str, rows: usize, tag: &str) {
    for i in 1..=4 {
        let s: String = (1..=rows)
            .map(|ln| format!("pub fn {prefix}{i}_row_{ln:03}() -> &'static str {{ \"{tag}\" }}\n"))
            .collect();
        fs::write(root.join(format!("{prefix}{i}.rs")), s).expect("write");
    }
}

#[test]
fn w15_01_batch_read_file_no_tail_starvation() {
    assert_eq!(
        (inline_budget_for_tool("read_file"), READ_FILE_INLINE_BUDGET),
        (49_152, 49_152)
    );
    let c4 = call_req(
        "b4",
        "read_file",
        json!({ "paths": ["f1.rs", "f2.rs", "f3.rs", "f4.rs"] }),
        ToolAccessMode::ReadOnly,
    );
    assert_eq!(
        inline_budget_for_call(&c4),
        MAX_READ_FILE_BATCH_INLINE_BUDGET
    );
    let ws = tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().into()).expect("ops");
    write_padded_files(ws.path(), "f", 320, "payload_padding_0123456789_abcdef");
    let out = ops.execute_single_approved(&c4, 0).expect("exec");
    assert!(out.ok && out.offloaded_handle.is_none());
    for i in 1..=4 {
        assert!(
            out.output_preview.contains(&format!("=== f{i}.rs"))
                && out.output_preview.contains(&format!("f{i}_row_320"))
        );
    }
    write_padded_files(
        ws.path(),
        "g",
        850,
        "extra_padding_0123456789_0123456789_END",
    );
    let g4 = call_req(
        "g4",
        "read_file",
        json!({ "paths": ["g1.rs", "g2.rs", "g3.rs", "g4.rs"] }),
        ToolAccessMode::ReadOnly,
    );
    let gout = ops.execute_single_approved(&g4, 0).expect("exec g");
    assert!(gout.ok && gout.offloaded_handle.is_none());
    for i in 1..=4 {
        assert!(
            gout.output_preview.contains(&format!("=== g{i}.rs"))
                && gout.output_preview.contains(&format!("g{i}_row_001"))
                && gout
                    .output_preview
                    .contains(&format!("pass path=\"g{i}.rs\" start_line="))
        );
    }
}

#[test]
fn w15_02_multi_replace_line_prefix_and_window_tolerance() {
    let ws = tempdir().expect("ws");
    let mut lines: Vec<String> = (1..=120)
        .map(|i| format!("let line_{i:03} = {i};"))
        .collect();
    let dup = [
        "fn helper() {",
        "    let x = 1;",
        "    let y = 2;",
        "    return x + y;",
        "}",
    ];
    for (off, row) in dup.iter().enumerate() {
        (lines[9 + off], lines[81 + off]) = ((*row).into(), (*row).into());
    }
    (lines[44], lines[45]) = ("let target_val = 42;".into(), "let next_val = 99;".into());
    let file = ws.path().join("demo.rs");
    fs::write(&file, format!("{}\n", lines.join("\n"))).expect("w");
    let ops = LocalWorkspaceOps::new(ws.path().into()).expect("ops");
    let p = edit(
        &ops,
        "p1",
        json!({ "path": "demo.rs", "old_str": "L45: let target_val = 42;\nL46: let next_val = 99;", "new_str": "L45: let target_val = 420;\nL46: let next_val = 990;" }),
    );
    assert!(p.ok, "err={:?}", p.error);
    let a = fs::read_to_string(&file).expect("r");
    assert!(a.contains("let target_val = 420;\nlet next_val = 990;") && !a.contains("L45: "));
    let w = edit(
        &ops,
        "w1",
        json!({ "path": "demo.rs", "old_str": dup.join("\n"), "new_str": "fn helper() {\n    let x = 10;\n    let y = 20;\n    return x + y;\n}", "start_line": 80, "end_line": 84 }),
    );
    assert!(w.ok, "err={:?}", w.error);
    let b = fs::read_to_string(&file).expect("rb");
    assert_eq!(
        (
            b.matches("let x = 1;").count(),
            b.matches("let x = 10;").count()
        ),
        (1, 1)
    );
}

#[test]
fn w15_03_edits_array_sequential_fallback() {
    let ws = tempdir().expect("ws");
    let file = ws.path().join("cfg.ini");
    fs::write(
        &file,
        "alpha = 1\nbeta = 2\ngamma = 3\ndup = 0\ndup = 0\nomega = 9\n",
    )
    .expect("w");
    let ops = LocalWorkspaceOps::new(ws.path().into()).expect("ops");
    let seq = edit(
        &ops,
        "s1",
        json!({ "path": "cfg.ini", "edits": [{ "old_str": "alpha = 1\nbeta = 2", "new_str": "alpha = 10\nbeta = 20" }, { "old_str": "beta = 20\ngamma = 3", "new_str": "beta = 200\ngamma = 300" }] }),
    );
    assert!(seq.ok, "err={:?}", seq.error);
    let updated = fs::read_to_string(&file).expect("r");
    assert!(updated.starts_with("alpha = 10\nbeta = 200\ngamma = 300\n"));
    let amb = edit(
        &ops,
        "s2",
        json!({ "path": "cfg.ini", "edits": [{ "old_str": "alpha = 10", "new_str": "alpha = 99" }, { "old_str": "dup = 0", "new_str": "dup = 1" }] }),
    );
    assert!(!amb.ok && fs::read_to_string(&file).expect("r2") == updated);
}

#[tokio::test]
async fn w15_04_large_repo_skeleton_zero_prefix_drift() {
    let ws = tempdir().expect("ws");
    for d in ["src", "tests", "legacy", "docs"] {
        fs::create_dir_all(ws.path().join(d)).expect("mkdir");
    }
    fs::write(ws.path().join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("c");
    for i in 0..12 {
        fs::write(
            ws.path().join(format!("src/mod_{i:02}.rs")),
            "pub fn f() {}\n",
        )
        .expect("s");
    }
    for i in 0..8 {
        fs::write(ws.path().join(format!("tests/t_{i:02}.rs")), "fn t() {}\n").expect("t");
        fs::write(
            ws.path().join(format!("legacy/old_{i:02}.rs")),
            "fn old() {}\n",
        )
        .expect("l");
    }
    for i in 0..6 {
        fs::write(ws.path().join(format!("docs/d_{i:02}.md")), "# doc\n").expect("d");
    }
    assert_eq!(scan_small_workspace_snapshot(ws.path()), None);
    let skel = scan_large_workspace_skeleton(ws.path()).expect("skeleton");
    assert!(
        skel.len() <= 900
            && skel.contains("active dirs:")
            && skel.contains("low-priority dirs:")
            && skel.contains("legacy")
            && skel.contains("docs")
    );
    let (reqs, evs) = run_turn(
        ws.path(),
        "w15-skel",
        ToolLoadingMode::Auto,
        false,
        "inspect",
        6,
        vec![
            tc_sse(
                "r1",
                "write_file",
                json!({ "path": "src/new_file.rs", "content": "pub fn n() {}\n" }),
            ),
            tc_sse("r2", "read_file", json!({ "path": "src/mod_00.rs" })),
            stop_sse("all done"),
        ],
    )
    .await;
    let hashes: Vec<String> = evs
        .into_iter()
        .filter_map(|e| {
            if let BridgeEvent::PromptPlanned { prefix_sha256, .. } = e {
                Some(prefix_sha256)
            } else {
                None
            }
        })
        .collect();
    assert!(hashes.len() == 3 && hashes[0] == hashes[1] && hashes[1] == hashes[2]);
    let sys = reqs[0]["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        sys.contains("Large-repo focus")
            && sys.contains("- Workspace layout (initial skeleton):")
            && sys.contains("- Model: deepseek-chat")
    );
}

#[tokio::test]
async fn w15_05_pre_conclude_verify_gate_once_and_clean_zero_tax() {
    let ws_a = tempdir().expect("ws_a");
    fs::write(ws_a.path().join("app.txt"), "hello\n").expect("app");
    let (reqs_a, _) = run_turn(
        ws_a.path(),
        "w15-clean",
        ToolLoadingMode::Progressive,
        true,
        "update app",
        20,
        vec![
            tc_sse(
                "e1",
                "edit_file",
                json!({ "path": "app.txt", "old_str": "hello", "new_str": "world" }),
            ),
            tc_sse("c1", "run_command", json!({ "command": "echo ok" })),
            stop_sse("clean done"),
        ],
    )
    .await;
    assert_eq!(
        reqs_a.len(),
        3,
        "clean turn must incur 0 VerifyGate requests"
    );

    let ws_b = tempdir().expect("ws_b");
    fs::write(ws_b.path().join("app.txt"), "hello\n").expect("app");
    let (reqs_b, evs_b) = run_turn(
        ws_b.path(),
        "w15-dirty",
        ToolLoadingMode::Full,
        true,
        "update app",
        20,
        vec![
            tc_sse("c0", "run_command", json!({ "command": "echo pre" })),
            tc_sse(
                "e2",
                "edit_file",
                json!({ "path": "app.txt", "old_str": "hello", "new_str": "world" }),
            ),
            tc_sse(
                "w2",
                "write_file",
                json!({ "path": "tmp_check.py", "content": "print(1)\n" }),
            ),
            stop_sse("first stop"),
            tc_sse("c2", "run_command", json!({ "command": "echo verified" })),
            tc_sse("rm2", "remove_file", json!({ "path": "tmp_check.py" })),
            stop_sse("verified"),
        ],
    )
    .await;
    let gate = serde_json::to_string(&reqs_b[4]["messages"]).expect("gate");
    assert_eq!(reqs_b.len(), 7);
    assert!(
        gate.contains("[Verify Gate]") && gate.contains("app.txt") && gate.contains("tmp_check.py")
    );
    assert!(!ws_b.path().join("tmp_check.py").exists());
    let mut prev_wm = 0u64;
    for ev in evs_b {
        if let BridgeEvent::TurnCompleted {
            confirmed_watermark,
            ..
        } = ev
        {
            assert!(confirmed_watermark.turn_index >= prev_wm);
            prev_wm = confirmed_watermark.turn_index;
        }
    }
}
