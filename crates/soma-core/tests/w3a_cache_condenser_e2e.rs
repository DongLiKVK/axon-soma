#![forbid(unsafe_code)]

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayClient, GatewayConfig, ProviderAuth};
use axon_live_cut::{
    DEFAULT_SHADOW_MAX_BYTES, IngressPolicy, OutputKind, ShadowVault, condense_tool_output,
    detect_output_kind, offload_tool_output,
};
use axon_protocol::{
    CanonicalSegment, GatewayRequest, PromptPlan, ProtocolVersion, SegmentKind, SessionMode,
    ToolAccessMode, ToolCallRequest, ToolSchema, TrustTier, UsageProvenance, sha256_hex,
};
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
use soma_core::{
    BridgeConfig, CreateSessionRequest, LocalWorkspaceOps, PROGRESSIVE_CORE_TOOLS, PermissionMode,
    SessionBridge, SubmitTurnRequest,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use uuid::Uuid;

type CapturedBodies = Arc<Mutex<Vec<(String, Value)>>>;

async fn spawn_mock_server(
    replies: Vec<(&'static str, String)>,
) -> (String, CapturedBodies, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let captured: CapturedBodies = Arc::new(Mutex::new(Vec::new()));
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
                    let cap_inner = Arc::clone(&cap);
                    let reps_inner = Arc::clone(&reps);
                    let idx_inner = Arc::clone(&i);
                    async move {
                        let path = req.uri().path().to_string();
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        cap_inner.lock().push((path, val));
                        let k = idx_inner.fetch_add(1, Ordering::SeqCst);
                        let (ct, body) = reps_inner.get(k).cloned().unwrap_or_else(|| {
                            (
                                "text/event-stream",
                                "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string(),
                            )
                        });
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, ct)
                                .body(Full::new(Bytes::from(body)))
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

fn mk_tool(name: &str, schema: Value) -> ToolSchema {
    ToolSchema {
        name: name.to_string(),
        description: format!("Tool {name}"),
        access_mode: ToolAccessMode::ReadOnly,
        input_schema: schema,
        idempotent: true,
    }
}

fn core_nine_tools() -> Vec<ToolSchema> {
    PROGRESSIVE_CORE_TOOLS
        .iter()
        .map(|name| {
            mk_tool(
                name,
                json!({
                    "type": "object",
                    "properties": {
                        "z_field": { "type": "string" },
                        "a_field": { "type": "integer" }
                    }
                }),
            )
        })
        .collect()
}

fn extended_tools_with_duplicate() -> Vec<ToolSchema> {
    let mut tools = core_nine_tools();
    tools.push(mk_tool("lsp_diagnostics", json!({ "type": "object" })));
    tools.push(mk_tool(
        "read_file",
        json!({ "type": "object", "properties": { "duplicate": { "type": "boolean" } } }),
    ));
    tools.push(mk_tool("ask_user", json!({ "type": "object" })));
    tools
}

fn mk_gateway_req(tools: Vec<ToolSchema>, model: &str) -> GatewayRequest {
    let stable = vec![
        CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "System instructions",
            vec![],
        ),
        CanonicalSegment::new(
            "u0",
            SegmentKind::UserMessage,
            TrustTier::User,
            true,
            "Hello",
            vec![],
        ),
    ];
    let digest = sha256_hex(b"System instructionsHello");
    GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: model.to_string(),
        plan: PromptPlan {
            plan_id: Uuid::new_v4(),
            session_id: "sess-w3a".to_string(),
            session_mode: SessionMode::WarmSession,
            model_id: model.to_string(),
            provider_id: "mock".to_string(),
            stable_prefix_segments: stable,
            dynamic_suffix_segments: vec![],
            active_tools: tools,
            prefix_bytes: 24,
            prefix_sha256: digest.clone(),
            plan_fingerprint: digest,
            compile_duration_us: 5,
            reused_from_plan_id: None,
        },
        stream: true,
        max_output_tokens: Some(128),
        temperature: Some(0.0),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    }
}

fn gw_client(url: String, model: &str) -> GatewayClient {
    GatewayClient::new(GatewayConfig {
        provider_id: "mock".to_string(),
        endpoint_url: url,
        default_model: model.to_string(),
        auth: ProviderAuth::Bearer("sk-test".to_string()),
        timeout_ms: 5_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    })
    .expect("client")
}

fn run_ops(
    ops: &LocalWorkspaceOps,
    id: &str,
    tool: &str,
    args: Value,
) -> soma_core::ToolExecutionOutput {
    ops.execute_single_approved(
        &ToolCallRequest {
            call_id: id.to_string(),
            tool_name: tool.to_string(),
            arguments: args,
            access_mode: ToolAccessMode::Mutating,
            timeout_ms: None,
        },
        8_192,
    )
    .expect("execute")
}

fn build_large_cargo_test_output() -> String {
    let mut raw = String::from("exit_code=101\n[stderr]\n");
    for i in 0..100 {
        raw.push_str(&format!(
            "   Compiling crate_dep_{i:03} v1.{i}.0 (registry+https://github.com/rust-lang/crates.io-index)\n"
        ));
    }
    raw.push_str("    Finished `test` profile [unoptimized + debuginfo] target(s) in 12.34s\n");
    raw.push_str("     Running unittests src/lib.rs (target/debug/deps/soma_core-abcdef)\n");
    raw.push_str("running 180 tests\n");
    for i in 0..179 {
        raw.push_str(&format!(
            "test module_{i:03}::sub::verifies_behavior_variant_{i:03} ... ok\n"
        ));
    }
    raw.push_str("test billing::reconcile::rejects_negative_refund ... FAILED\n\n");
    raw.push_str("failures:\n\n");
    raw.push_str("---- billing::reconcile::rejects_negative_refund stdout ----\n");
    raw.push_str("thread 'billing::reconcile::rejects_negative_refund' panicked at crates/soma-core/src/billing.rs:137:9:\n");
    raw.push_str(
        "assertion `left == right` failed\n  left: Err(\"ok\")\n right: Err(\"negative\")\n\n",
    );
    raw.push_str("failures:\n    billing::reconcile::rejects_negative_refund\n\n");
    raw.push_str("test result: FAILED. 179 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s\n");
    raw
}

fn build_large_cargo_check_clippy_output() -> String {
    let mut raw = String::from("exit_code=101\n[stderr]\n");
    for i in 0..120 {
        raw.push_str(&format!(
            "    Checking workspace_pkg_{i:03} v0.1.{i} (D:/repo/crates/pkg_{i:03})\n"
        ));
    }
    raw.push_str("warning: unused variable `cache_hit`\n");
    raw.push_str("  --> crates/soma-core/src/router.rs:84:9\n");
    raw.push_str("   |\n84 |     let cache_hit = true;\n   |         ^^^^^^^^^ help: if this is intentional, prefix it with an underscore: `_cache_hit`\n\n");
    raw.push_str("error[E0308]: mismatched types\n");
    raw.push_str("  --> crates/soma-core/src/ledger.rs:212:18\n");
    raw.push_str("   |\n212 |     let total: u64 = -1i64;\n    |                ---   ^^^^^ expected `u64`, found `i64`\n");
    raw.push_str("   = help: convert explicitly or change type\n\n");
    raw.push_str(
        "error: could not compile `soma-core` (lib) due to 1 previous error; 1 warning emitted\n",
    );
    raw
}

fn build_large_pytest_output() -> String {
    let mut raw = String::from("exit_code=1\n=== test session starts ===\n");
    raw.push_str("platform win32 -- Python 3.12.2, pytest-8.3.0, pluggy-1.5.0\n");
    raw.push_str(
        "rootdir: D:/repo\nconfigfile: pyproject.toml\ncollecting ... collected 120 items\n\n",
    );
    for i in 0..119 {
        raw.push_str(&format!(
            "tests/unit/test_service_{i:03}.py::test_valid_case_with_long_name_{i:03} PASSED [{:>3}%]\n",
            (i * 100) / 120
        ));
    }
    raw.push_str("tests/unit/test_auth.py::test_token_expiry FAILED [100%]\n");
    raw.push_str("\n=== FAILURES ===\n");
    raw.push_str("______________________ test_token_expiry ______________________\n");
    raw.push_str("tests/unit/test_auth.py:73: in test_token_expiry\n");
    raw.push_str("    assert verify_token(expired) is False\n");
    raw.push_str("E   AssertionError: assert True is False\n");
    raw.push_str("\n=== short test summary info ===\n");
    raw.push_str("FAILED tests/unit/test_auth.py::test_token_expiry - AssertionError: assert True is False\n");
    raw.push_str(
        "======================== 1 failed, 119 passed in 2.45s ========================\n",
    );
    raw
}

fn build_large_unittest_output() -> String {
    let mut raw = String::from("exit_code=1\n");
    for i in 0..95 {
        raw.push_str(&format!(
            "test_case_{i:03}_handles_valid_payload (tests.test_api.ApiTests) ... ok\n"
        ));
    }
    raw.push_str("test_rejects_expired (tests.test_api.ApiTests) ... FAIL\n");
    raw.push_str("======================================================================\n");
    raw.push_str("FAIL: test_rejects_expired (tests.test_api.ApiTests)\n");
    raw.push_str("----------------------------------------------------------------------\n");
    raw.push_str("Traceback (most recent call last):\n");
    raw.push_str("  File \"tests/test_api.py\", line 99, in test_rejects_expired\n");
    raw.push_str("    self.assertEqual(resp.status, 401)\n");
    raw.push_str("AssertionError: 200 != 401\n");
    raw.push_str("----------------------------------------------------------------------\n");
    raw.push_str("Ran 96 tests in 0.881s\n\nFAILED (failures=1)\n");
    raw
}

fn build_large_tsc_and_vitest_outputs() -> (String, String) {
    let mut tsc = String::from("exit_code=2\n");
    for i in 0..100 {
        tsc.push_str(&format!(
            "PASS src/components/widget_{i:03}.test.tsx (14 ms) - renders cleanly with default props\n"
        ));
    }
    tsc.push_str("src/billing/invoice.ts(45,12): error TS2322: Type 'string' is not assignable to type 'number'.\n");
    tsc.push_str("  Type 'string' cannot be converted to numeric cents.\n");
    tsc.push_str("Found 1 error in src/billing/invoice.ts:45\n");

    let mut vitest = String::from("exit_code=1\nRUN v2.1.4 D:/repo/web\n");
    for i in 0..110 {
        vitest.push_str(&format!(
            " ✓ src/hooks/use_feature_{i:03}.test.ts > returns stable memoized state for iteration {i} 9ms\n"
        ));
    }
    vitest.push_str(" FAIL src/cart/total.test.ts > applies coupon discount\n");
    vitest.push_str("AssertionError: expected 90 to be 85\n");
    vitest.push_str(" at src/cart/total.test.ts:61:19\n");
    vitest.push_str("Test Files 1 failed | 110 passed (111)\n");
    vitest.push_str("Tests 1 failed | 110 passed (111)\n");
    (tsc, vitest)
}

fn build_large_git_diff_output() -> String {
    let mut raw = String::new();
    for f in 0..6 {
        raw.push_str(&format!(
            "diff --git a/crates/soma-core/src/mod_{f}.rs b/crates/soma-core/src/mod_{f}.rs\n"
        ));
        raw.push_str(&format!(
            "--- a/crates/soma-core/src/mod_{f}.rs\n+++ b/crates/soma-core/src/mod_{f}.rs\n"
        ));
        raw.push_str("@@ -10,45 +10,46 @@ pub fn execute_batch()\n");
        for l in 0..40 {
            raw.push_str(&format!(
                "     let unchanged_context_item_{l:02} = compute_stable_value({l}, config);\n"
            ));
        }
        raw.push_str("-    let retry_budget = 2;\n+    let retry_budget = 4;\n");
    }
    raw
}

// ===========================================================================
// Deliverable 1: True Append-Only Tool Cache (5 E2E Tests)
// ===========================================================================

#[tokio::test]
async fn t01_openai_chat_append_only_tools_and_prefix_byte_invariance() {
    let (url, cap, srv) = spawn_mock_server(vec![]).await;
    let client = gw_client(url, "gpt-5");
    client
        .send_openai_chat_stream(&mk_gateway_req(core_nine_tools(), "gpt-5"), |_| {})
        .await
        .expect("core");
    client
        .send_openai_chat_stream(
            &mk_gateway_req(extended_tools_with_duplicate(), "gpt-5"),
            |_| {},
        )
        .await
        .expect("ext");
    let bodies = cap.lock().clone();
    let t0 = bodies[0].1["tools"].as_array().expect("t0");
    let t1 = bodies[1].1["tools"].as_array().expect("t1");
    let names1: Vec<&str> = t1
        .iter()
        .map(|x| x["function"]["name"].as_str().expect("name"))
        .collect();
    let mut expected = PROGRESSIVE_CORE_TOOLS.to_vec();
    expected.extend(["lsp_diagnostics", "ask_user"]);
    assert_eq!(names1, expected);
    let n = PROGRESSIVE_CORE_TOOLS.len();
    assert_eq!(
        serde_json::to_vec(t0).unwrap(),
        serde_json::to_vec(&t1[..n]).unwrap()
    );
    srv.abort();
}

#[tokio::test]
async fn t02_openai_responses_append_only_tools_and_prefix_byte_invariance() {
    let sse = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"model\":\"gpt-5\"}}\n\n".to_string();
    let (url, cap, srv) = spawn_mock_server(vec![
        ("text/event-stream", sse.clone()),
        ("text/event-stream", sse),
    ])
    .await;
    let client = gw_client(url, "gpt-5");
    client
        .send_openai_responses_stream_cancellable(
            &mk_gateway_req(core_nine_tools(), "gpt-5"),
            None,
            |_| {},
        )
        .await
        .expect("core");
    client
        .send_openai_responses_stream_cancellable(
            &mk_gateway_req(extended_tools_with_duplicate(), "gpt-5"),
            None,
            |_| {},
        )
        .await
        .expect("ext");
    let bodies = cap.lock().clone();
    let t0 = bodies[0].1["tools"].as_array().expect("t0");
    let t1 = bodies[1].1["tools"].as_array().expect("t1");
    let names1: Vec<&str> = t1
        .iter()
        .map(|x| x["name"].as_str().expect("name"))
        .collect();
    let mut expected = PROGRESSIVE_CORE_TOOLS.to_vec();
    expected.extend(["lsp_diagnostics", "ask_user"]);
    assert_eq!(names1, expected);
    let n = PROGRESSIVE_CORE_TOOLS.len();
    assert_eq!(
        serde_json::to_vec(t0).unwrap(),
        serde_json::to_vec(&t1[..n]).unwrap()
    );
    srv.abort();
}

#[tokio::test]
async fn t03_anthropic_append_only_tools_prefix_invariance_and_breakpoint_cap() {
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string();
    let (url, cap, srv) = spawn_mock_server(vec![
        ("text/event-stream", sse.clone()),
        ("text/event-stream", sse),
    ])
    .await;
    let client = gw_client(url, "claude-sonnet-4-5");
    client
        .send_anthropic_messages_stream(
            &mk_gateway_req(core_nine_tools(), "claude-sonnet-4-5"),
            |_| {},
        )
        .await
        .expect("core");
    client
        .send_anthropic_messages_stream(
            &mk_gateway_req(extended_tools_with_duplicate(), "claude-sonnet-4-5"),
            |_| {},
        )
        .await
        .expect("ext");
    let bodies = cap.lock().clone();
    let t0 = bodies[0].1["tools"].as_array().expect("t0");
    let t1 = bodies[1].1["tools"].as_array().expect("t1");
    let n = PROGRESSIVE_CORE_TOOLS.len();
    assert_eq!(t1[n - 1]["name"], "load_tools");
    assert_eq!(t1[n - 1]["cache_control"]["type"], "ephemeral");
    assert_eq!(t1[n + 1]["name"], "ask_user");
    assert_eq!(t1[n + 1]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        serde_json::to_vec(t0).unwrap(),
        serde_json::to_vec(&t1[..n]).unwrap()
    );

    let mut markers = 0usize;
    for key in ["tools", "system"] {
        if let Some(arr) = bodies[1].1.get(key).and_then(Value::as_array) {
            markers += arr
                .iter()
                .filter(|x| x.get("cache_control").is_some())
                .count();
        }
    }
    if let Some(msgs) = bodies[1].1.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                markers += blocks
                    .iter()
                    .filter(|x| x.get("cache_control").is_some())
                    .count();
            }
        }
    }
    assert!(markers <= 4, "anthropic cache_control count {markers} > 4");
    srv.abort();
}

#[tokio::test]
async fn t04_gemini_append_only_function_declarations_and_byte_invariance() {
    let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n".to_string();
    let (url, cap, srv) = spawn_mock_server(vec![
        ("text/event-stream", sse.clone()),
        ("text/event-stream", sse),
    ])
    .await;
    let client = gw_client(format!("{url}/v1beta"), "gemini-2.5-pro");
    client
        .send_gemini_stream_cancellable(
            &mk_gateway_req(core_nine_tools(), "gemini-2.5-pro"),
            None,
            |_| {},
        )
        .await
        .expect("core");
    client
        .send_gemini_stream_cancellable(
            &mk_gateway_req(extended_tools_with_duplicate(), "gemini-2.5-pro"),
            None,
            |_| {},
        )
        .await
        .expect("ext");
    let bodies = cap.lock().clone();
    let t0 = bodies[0].1["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("t0");
    let t1 = bodies[1].1["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("t1");
    let names1: Vec<&str> = t1
        .iter()
        .map(|x| x["name"].as_str().expect("name"))
        .collect();
    let mut expected = PROGRESSIVE_CORE_TOOLS.to_vec();
    expected.extend(["lsp_diagnostics", "ask_user"]);
    assert_eq!(names1, expected);
    let n = PROGRESSIVE_CORE_TOOLS.len();
    assert_eq!(
        serde_json::to_vec(t0).unwrap(),
        serde_json::to_vec(&t1[..n]).unwrap()
    );
    srv.abort();
}

#[tokio::test]
async fn t05_session_bridge_load_tools_preserves_wire_prefix_bytes() {
    let load_sse = "data: {\"id\":\"1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_lt\",\"type\":\"function\",\"function\":{\"name\":\"load_tools\",\"arguments\":\"{\\\"names\\\":[\\\"lsp_diagnostics\\\",\\\"git_diff\\\"]}\"}}]},\"finish_reason\":null}]}\n\ndata: {\"id\":\"1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20}}\n\ndata: [DONE]\n\n".to_string();
    let done_sse = "data: {\"id\":\"2\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ready\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":110,\"completion_tokens\":5}}\n\ndata: [DONE]\n\n".to_string();
    let (url, cap, srv) = spawn_mock_server(vec![
        ("text/event-stream", load_sse),
        ("text/event-stream", done_sse),
    ])
    .await;

    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: Some(GatewayConfig {
            provider_id: "mock".to_string(),
            endpoint_url: format!("{url}/v1"),
            default_model: "m".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 5_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        }),
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("bridge");
    bridge.set_tool_loading_mode(ToolLoadingMode::Progressive);
    bridge
        .create_session(CreateSessionRequest {
            session_id: "s-w3a".to_string(),
            model_id: "m".to_string(),
            provider_id: "mock".to_string(),
            timestamp_ms: 1_000,
        })
        .expect("create");
    bridge
        .set_permission_mode("s-w3a", PermissionMode::SafeAuto)
        .expect("perm");

    let out = bridge
        .submit_turn(
            "s-w3a",
            SubmitTurnRequest {
                content: "load tools".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                attachment_ids: vec![],
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("turn");
    assert_eq!(out.output_text.as_deref(), Some("ready"));

    let bodies = cap.lock().clone();
    assert_eq!(bodies.len(), 2);
    let r0 = bodies[0].1["tools"].as_array().expect("r0");
    let r1 = bodies[1].1["tools"].as_array().expect("r1");
    let n = PROGRESSIVE_CORE_TOOLS.len();
    assert_eq!(r0.len(), n);
    assert_eq!(r1.len(), n);
    assert_eq!(
        serde_json::to_vec(r0).unwrap(),
        serde_json::to_vec(r1).unwrap()
    );
    assert_eq!(
        bridge.session_activated_tools("s-w3a").expect("activated"),
        vec!["git_diff".to_string(), "lsp_diagnostics".to_string()]
    );
    srv.abort();
}

// ===========================================================================
// Deliverable 2: Deterministic Output Condenser (6 E2E Tests)
// ===========================================================================

#[test]
fn t06_cargo_test_condenser_over_65_pct_and_shadow_recall() {
    let dir = tempdir().expect("dir");
    let vault = ShadowVault::open(dir.path(), "s-cargo", DEFAULT_SHADOW_MAX_BYTES).expect("vault");
    let raw = build_large_cargo_test_output();
    let outcome = offload_tool_output(
        Some(&vault),
        "call-cargo-test",
        "run_command",
        false,
        Some("exit 101"),
        &raw,
        &IngressPolicy::default(),
        1_000,
    );
    assert!(outcome.offloaded);
    assert!(outcome.is_failure);
    let pct = (1.0 - (outcome.content.len() as f64 / raw.len() as f64)) * 100.0;
    eprintln!(
        "condenser_cargo_test: raw={}B inline={}B saved={pct:.2}%",
        raw.len(),
        outcome.content.len()
    );
    assert!(pct >= 65.0, "expected >=65% compression, got {pct:.2}%");
    assert!(outcome.content.contains("exit_code=101"));
    assert!(
        outcome
            .content
            .contains("crates/soma-core/src/billing.rs:137:9")
    );
    assert!(
        outcome
            .content
            .contains("billing::reconcile::rejects_negative_refund")
    );
    assert!(outcome.content.contains("test result: FAILED"));
    let sref = outcome.shadow_ref.expect("shadow ref");
    let recalled = vault
        .read(&sref, None, None, raw.len() + 2048)
        .expect("recall");
    assert!(recalled.contains("verifies_behavior_variant_000"));
    assert!(recalled.contains("billing.rs:137:9"));
}

#[test]
fn t07_cargo_check_clippy_condenser_over_65_pct_and_shadow_recall() {
    let dir = tempdir().expect("dir");
    let vault = ShadowVault::open(dir.path(), "s-check", DEFAULT_SHADOW_MAX_BYTES).expect("vault");
    let raw = build_large_cargo_check_clippy_output();
    let outcome = offload_tool_output(
        Some(&vault),
        "call-cargo-check",
        "run_command",
        false,
        Some("check failed"),
        &raw,
        &IngressPolicy::default(),
        1_000,
    );
    assert!(outcome.offloaded);
    let pct = (1.0 - (outcome.content.len() as f64 / raw.len() as f64)) * 100.0;
    eprintln!(
        "condenser_cargo_check: raw={}B inline={}B saved={pct:.2}%",
        raw.len(),
        outcome.content.len()
    );
    assert!(pct >= 65.0, "expected >=65% compression, got {pct:.2}%");
    assert!(outcome.content.contains("error[E0308]"));
    assert!(
        outcome
            .content
            .contains("crates/soma-core/src/ledger.rs:212:18")
    );
    assert!(
        outcome
            .content
            .contains("crates/soma-core/src/router.rs:84:9")
    );
    let sref = outcome.shadow_ref.expect("shadow ref");
    assert!(
        vault
            .read(&sref, None, None, raw.len() + 2048)
            .expect("recall")
            .contains("workspace_pkg_000")
    );
}

#[test]
fn t08_python_pytest_and_unittest_condenser_over_65_pct() {
    let dir = tempdir().expect("dir");
    let vault = ShadowVault::open(dir.path(), "s-py", DEFAULT_SHADOW_MAX_BYTES).expect("vault");

    let pytest_raw = build_large_pytest_output();
    let py_out = offload_tool_output(
        Some(&vault),
        "call-pytest",
        "run_command",
        false,
        None,
        &pytest_raw,
        &IngressPolicy::default(),
        1_000,
    );
    assert!(py_out.offloaded);
    let py_pct = (1.0 - (py_out.content.len() as f64 / pytest_raw.len() as f64)) * 100.0;
    eprintln!(
        "condenser_pytest: raw={}B inline={}B saved={py_pct:.2}%",
        pytest_raw.len(),
        py_out.content.len()
    );
    assert!(py_pct >= 65.0, "expected >=65%, got {py_pct:.2}%");
    assert!(py_out.content.contains("tests/unit/test_auth.py:73"));
    assert!(
        py_out
            .content
            .contains("AssertionError: assert True is False")
    );
    assert!(py_out.content.contains("1 failed, 119 passed"));

    let unittest_raw = build_large_unittest_output();
    let ut_out = condense_tool_output("run_command", &unittest_raw, 4096).expect("unittest");
    assert_eq!(ut_out.kind, OutputKind::PythonTest);
    eprintln!(
        "condenser_unittest: raw={}B inline={}B saved={}%",
        ut_out.original_bytes, ut_out.condensed_bytes, ut_out.compression_ratio_pct
    );
    assert!(ut_out.compression_ratio_pct >= 65);
    assert!(ut_out.condensed.contains("tests/test_api.py\", line 99"));
    assert!(ut_out.condensed.contains("AssertionError: 200 != 401"));
    assert!(ut_out.condensed.contains("FAILED (failures=1)"));
}

#[test]
fn t09_ts_tsc_and_vitest_condenser_over_65_pct() {
    let dir = tempdir().expect("dir");
    let vault = ShadowVault::open(dir.path(), "s-ts", DEFAULT_SHADOW_MAX_BYTES).expect("vault");
    let (tsc_raw, vitest_raw) = build_large_tsc_and_vitest_outputs();

    let tsc_out = offload_tool_output(
        Some(&vault),
        "call-tsc",
        "run_command",
        false,
        None,
        &tsc_raw,
        &IngressPolicy::default(),
        1_000,
    );
    assert!(tsc_out.offloaded);
    let tsc_pct = (1.0 - (tsc_out.content.len() as f64 / tsc_raw.len() as f64)) * 100.0;
    eprintln!(
        "condenser_tsc: raw={}B inline={}B saved={tsc_pct:.2}%",
        tsc_raw.len(),
        tsc_out.content.len()
    );
    assert!(tsc_pct >= 65.0, "expected >=65%, got {tsc_pct:.2}%");
    assert!(tsc_out.content.contains("error TS2322"));
    assert!(tsc_out.content.contains("src/billing/invoice.ts(45,12)"));

    let vitest_out = offload_tool_output(
        Some(&vault),
        "call-vitest",
        "run_command",
        false,
        None,
        &vitest_raw,
        &IngressPolicy::default(),
        1_001,
    );
    assert!(vitest_out.offloaded);
    let vt_pct = (1.0 - (vitest_out.content.len() as f64 / vitest_raw.len() as f64)) * 100.0;
    eprintln!(
        "condenser_vitest: raw={}B inline={}B saved={vt_pct:.2}%",
        vitest_raw.len(),
        vitest_out.content.len()
    );
    assert!(vt_pct >= 65.0, "expected >=65%, got {vt_pct:.2}%");
    assert!(vitest_out.content.contains("src/cart/total.test.ts:61:19"));
    assert!(vitest_out.content.contains("Test Files 1 failed"));
}

#[test]
fn t10_git_diff_condenser_over_65_pct_with_line_range_shadow_recall() {
    let dir = tempdir().expect("dir");
    let vault = ShadowVault::open(dir.path(), "s-diff", DEFAULT_SHADOW_MAX_BYTES).expect("vault");
    let raw = build_large_git_diff_output();
    let outcome = offload_tool_output(
        Some(&vault),
        "call-diff",
        "git_diff",
        true,
        None,
        &raw,
        &IngressPolicy::default(),
        1_000,
    );
    assert!(outcome.offloaded);
    let pct = (1.0 - (outcome.content.len() as f64 / raw.len() as f64)) * 100.0;
    eprintln!(
        "condenser_git_diff: raw={}B inline={}B saved={pct:.2}%",
        raw.len(),
        outcome.content.len()
    );
    assert!(pct >= 65.0, "expected >=65%, got {pct:.2}%");
    assert!(
        outcome
            .content
            .contains("file: crates/soma-core/src/mod_0.rs")
    );
    assert!(outcome.content.contains("hunk L4:"));
    assert!(outcome.content.contains("+let retry_budget = 4;"));
    let sref = outcome.shadow_ref.expect("shadow ref");
    let slice = vault
        .read(&format!("{sref}#L44-L47"), None, None, 4096)
        .expect("line recall");
    assert!(slice.contains("-    let retry_budget = 2;"));
    assert!(slice.contains("+    let retry_budget = 4;"));
}

#[test]
fn t11_condenser_fail_closed_without_shadow_vault() {
    let raw = build_large_cargo_test_output();
    assert_eq!(
        detect_output_kind("run_command", &raw),
        OutputKind::CargoBuildOrTest
    );
    let outcome = offload_tool_output(
        None,
        "call-no-vault",
        "run_command",
        false,
        None,
        &raw,
        &IngressPolicy::default(),
        1_000,
    );
    assert!(!outcome.offloaded);
    assert_eq!(outcome.content, raw);
    assert_eq!(
        outcome.fail_closed_reason.as_deref(),
        Some("shadow_vault_unavailable")
    );
}

// ===========================================================================
// Deliverable 3: Non-Claude Edit Self-Healing (8 E2E Tests)
// ===========================================================================

#[test]
fn t12_edit_file_exact_match_omits_normalized_marker() {
    let ws = tempdir().expect("ws");
    let file = ws.path().join("app.rs");
    fs::write(&file, "fn main() {\n    let a = 1;\n}\n").expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_ops(
        &ops,
        "e1",
        "edit_file",
        json!({
            "path": "app.rs",
            "old_str": "    let a = 1;",
            "new_str": "    let a = 2;"
        }),
    );
    assert!(out.ok, "{:?}", out.error);
    assert!(!out.output_preview.contains("normalized_indent_match"));
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "fn main() {\n    let a = 2;\n}\n"
    );
}

#[test]
fn t13_edit_file_heals_unique_indent_and_trailing_ws_with_marker() {
    let ws = tempdir().expect("ws");
    let file = ws.path().join("worker.rs");
    fs::write(
        &file,
        "fn run() {\n    if ok {   \n        let n = 1;\t\n    }\n}\n",
    )
    .expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_ops(
        &ops,
        "e2",
        "edit_file",
        json!({
            "path": "worker.rs",
            "old_str": "if ok {\n    let n = 1;\n}",
            "new_str": "if ok {\n    let n = 2;\n    notify();\n}"
        }),
    );
    assert!(out.ok, "{:?}", out.error);
    assert!(
        out.output_preview.contains("normalized_indent_match=1"),
        "preview={}",
        out.output_preview
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "fn run() {\n    if ok {\n        let n = 2;\n        notify();\n    }\n}\n"
    );
}

#[test]
fn t14_multi_replace_mixed_exact_and_normalized_preserves_crlf() {
    let ws = tempdir().expect("ws");
    let file = ws.path().join("svc.rs");
    fs::write(
        &file,
        "fn alpha() {\r\n    let a = 1;\r\n}\r\nfn beta() {\r\n    if on {\r\n        let b = 2;  \r\n    }\r\n}\r\n",
    )
    .expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_ops(
        &ops,
        "mr1",
        "multi_replace",
        json!({
            "path": "svc.rs",
            "edits": [
                { "old_str": "    let a = 1;", "new_str": "    let a = 10;" },
                { "old_str": "if on {\n    let b = 2;\n}", "new_str": "if on {\n    let b = 20;\n}" }
            ]
        }),
    );
    assert!(out.ok, "{:?}", out.error);
    assert!(
        out.output_preview.contains("normalized_indent_match=1"),
        "preview={}",
        out.output_preview
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "fn alpha() {\r\n    let a = 10;\r\n}\r\nfn beta() {\r\n    if on {\r\n        let b = 20;\r\n    }\r\n}\r\n"
    );
}

#[test]
fn t15_edit_file_heals_unique_normalized_match_inside_window() {
    let ws = tempdir().expect("ws");
    let file = ws.path().join("win.rs");
    fs::write(
        &file,
        "fn first() {\n    if ok {\n        let flag = false;\n    }\n}\nfn second() {\n        if ok {\n            let flag = false;  \n        }\n}\n",
    )
    .expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_ops(
        &ops,
        "e-win",
        "edit_file",
        json!({
            "path": "win.rs",
            "old_str": "if ok {\n    let flag = false;\n}",
            "new_str": "if ok {\n    let flag = true;\n}",
            "start_line": 6,
            "end_line": 10
        }),
    );
    assert!(out.ok, "{:?}", out.error);
    assert!(
        out.output_preview.contains("normalized_indent_match=1"),
        "preview={}",
        out.output_preview
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "fn first() {\n    if ok {\n        let flag = false;\n    }\n}\nfn second() {\n        if ok {\n            let flag = true;\n        }\n}\n"
    );
}

#[test]
fn t16_edit_file_rejects_multiple_normalized_candidates_zero_write() {
    let ws = tempdir().expect("ws");
    let orig = "fn a() {\n    let v = 1;\n}\nfn b() {\n        let v = 1;\n}\n";
    let file = ws.path().join("dup.rs");
    fs::write(&file, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_ops(
        &ops,
        "e-dup",
        "edit_file",
        json!({
            "path": "dup.rs",
            "old_str": "          let v = 1;",
            "new_str": "          let v = 2;"
        }),
    );
    assert!(!out.ok);
    let err = out.error.unwrap_or_default();
    assert!(
        err.contains("matched 2 times after whitespace/indent normalization"),
        "err={err}"
    );
    assert!(err.contains("L2:") && err.contains("L5:"), "err={err}");
    assert_eq!(fs::read_to_string(&file).unwrap(), orig);
}

#[test]
fn t17_edit_file_rejects_broken_relative_indentation() {
    let ws = tempdir().expect("ws");
    let orig = "fn f() {\n    if ok {\n        inner();\n    }\n}\n";
    let file = ws.path().join("rel.rs");
    fs::write(&file, orig).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_ops(
        &ops,
        "e-rel",
        "edit_file",
        json!({
            "path": "rel.rs",
            "old_str": "if ok {\ninner();\n}",
            "new_str": "if ok {\nother();\n}"
        }),
    );
    assert!(!out.ok);
    assert!(out.error.unwrap_or_default().contains("not found"));
    assert_eq!(fs::read_to_string(&file).unwrap(), orig);
}

#[test]
fn t18_edit_file_miss_returns_plus_minus_5_lines_and_line_hint() {
    let ws = tempdir().expect("ws");
    let mut rows = Vec::new();
    for i in 1..=25 {
        if i == 12 {
            rows.push("    let retry_delay_ms = 500;".to_string());
        } else {
            rows.push(format!("    let item_{i} = {i};"));
        }
    }
    let file = ws.path().join("cfg.rs");
    fs::write(&file, format!("{}\n", rows.join("\n"))).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = run_ops(
        &ops,
        "e-miss",
        "edit_file",
        json!({
            "path": "cfg.rs",
            "old_str": "let retry_delay_ms = 9999;",
            "new_str": "let retry_delay_ms = 1000;"
        }),
    );
    assert!(!out.ok);
    let err = out.error.unwrap_or_default();
    assert!(err.contains("start_line=12, end_line=12"), "err={err}");
    assert!(err.contains("L7:") && err.contains("L12:") && err.contains("L17:"));
    assert!(!err.contains("L6:"));
    assert!(!err.contains("L18:"));
}

#[test]
fn t19_edit_file_single_turn_recovery_from_diagnostic_hint() {
    let ws = tempdir().expect("ws");
    let mut rows = Vec::new();
    for i in 1..=15 {
        if i == 10 {
            rows.push("    let max_batch_size = 32;".to_string());
        } else {
            rows.push(format!("    let other_{i} = {i};"));
        }
    }
    let file = ws.path().join("batch.rs");
    fs::write(&file, format!("{}\n", rows.join("\n"))).expect("write");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let miss = run_ops(
        &ops,
        "e-miss1",
        "edit_file",
        json!({
            "path": "batch.rs",
            "old_str": "let max_batch_size = 64;",
            "new_str": "let max_batch_size = 128;"
        }),
    );
    assert!(!miss.ok);
    let err = miss.error.unwrap_or_default();
    assert!(err.contains("L10:     let max_batch_size = 32;"));
    assert!(err.contains("start_line=10, end_line=10"));

    let retry = run_ops(
        &ops,
        "e-retry2",
        "edit_file",
        json!({
            "path": "batch.rs",
            "old_str": "let max_batch_size = 32;",
            "new_str": "let max_batch_size = 128;",
            "start_line": 10,
            "end_line": 10
        }),
    );
    assert!(retry.ok, "{:?}", retry.error);
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .contains("    let max_batch_size = 128;")
    );
}
