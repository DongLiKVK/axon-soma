#![forbid(unsafe_code)]

//! End-to-end integration tests for `soma-core` headless bench runner and HarnessTax metrics.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use http::header::CONTENT_TYPE;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::headless::{
    EXIT_APPROVAL_BLOCKED, EXIT_CONFIG_ERROR, EXIT_GATEWAY_ERROR, EXIT_LIMIT_EXCEEDED, EXIT_OK,
    HeadlessOutputFormat, HeadlessRunArgs, HeadlessRunReport, execute_headless_run_with_env,
    format_report,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Clone)]
struct MockSseReply {
    content: Option<String>,
    tool_calls: Vec<(String, String, Value)>,
    prompt_tokens: u64,
    cached_tokens: u64,
    completion_tokens: u64,
    delay: Duration,
}

impl MockSseReply {
    fn text(
        text: impl Into<String>,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
    ) -> Self {
        Self {
            content: Some(text.into()),
            tool_calls: Vec::new(),
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            delay: Duration::ZERO,
        }
    }

    fn tool_call(
        call_id: impl Into<String>,
        name: impl Into<String>,
        args: Value,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
    ) -> Self {
        Self {
            content: None,
            tool_calls: vec![(call_id.into(), name.into(), args)],
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            delay: Duration::ZERO,
        }
    }

    fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn to_sse(&self, model: &str) -> String {
        let mut out = String::new();
        if let Some(ref text) = self.content {
            let chunk = json!({
                "id": "mock-chunk",
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": { "content": text }
                }]
            });
            out.push_str(&format!("data: {chunk}\n\n"));
        }
        for (idx, (call_id, name, args)) in self.tool_calls.iter().enumerate() {
            let args_json = serde_json::to_string(args).expect("serialize args");
            let chunk = json!({
                "id": "mock-chunk",
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": idx,
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": args_json
                            }
                        }]
                    }
                }]
            });
            out.push_str(&format!("data: {chunk}\n\n"));
        }
        let finish_reason = if self.tool_calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        let usage_chunk = json!({
            "id": "mock-chunk",
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": finish_reason
            }],
            "usage": {
                "prompt_tokens": self.prompt_tokens,
                "completion_tokens": self.completion_tokens,
                "prompt_tokens_details": {
                    "cached_tokens": self.cached_tokens
                }
            }
        });
        out.push_str(&format!("data: {usage_chunk}\n\n"));
        out.push_str("data: [DONE]\n\n");
        out
    }
}

async fn spawn_mock_openai(
    script: Vec<MockSseReply>,
    repeat_last: bool,
) -> (SocketAddr, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_srv = Arc::clone(&counter);
    let script = Arc::new(script);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let c = Arc::clone(&counter_srv);
            let s = Arc::clone(&script);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let c = Arc::clone(&c);
                    let s = Arc::clone(&s);
                    async move {
                        let _ = req.into_body().collect().await;
                        let idx = c.fetch_add(1, Ordering::SeqCst);
                        let reply = if idx < s.len() {
                            s[idx].clone()
                        } else if repeat_last && !s.is_empty() {
                            s[s.len() - 1].clone()
                        } else {
                            MockSseReply::text("unexpected extra call", 10, 0, 1)
                        };
                        if !reply.delay.is_zero() {
                            tokio::time::sleep(reply.delay).await;
                        }
                        let sse = reply.to_sse("mock-bench-model");
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .expect("response"),
                        )
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    (addr, counter, handle)
}

fn base_args(workspace: PathBuf, data_dir: PathBuf) -> HeadlessRunArgs {
    HeadlessRunArgs {
        prompt: None,
        prompt_file: None,
        workspace: Some(workspace),
        data_dir,
        session: None,
        permission_mode: None,
        model: None,
        max_rounds: None,
        timeout_secs: Some(30),
        output_format: HeadlessOutputFormat::Jsonl,
        no_engine: true,
        continue_latest: false,
        resume: None,
        worktree: None,
        allowed_tools: Vec::new(),
        disallowed_tools: Vec::new(),
        max_budget_usd: None,
        json_schema: None,
    }
}

fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    move |key: &str| map.get(key).cloned()
}

#[tokio::test]
async fn headless_plan_only_zero_key_formats_text_json_jsonl() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let data = tmp.path().join("data");
    fs::create_dir_all(&ws).expect("create ws");
    fs::write(ws.join("README.md"), "# Demo\n").expect("seed");

    let mut args = base_args(ws, data);
    args.session = Some("plan-only-smoke".to_string());
    args.permission_mode = Some("plan_only".to_string());
    args.prompt = Some("Inspect README.md and summarize the plan.".to_string());

    let report = execute_headless_run_with_env(args, None, env_map(&[])).await;
    assert!(report.ok, "unexpected error: {:?}", report.error);
    assert_eq!(report.exit_code, EXIT_OK);
    assert!(report.dry_run);
    assert_eq!(report.permission_mode, "plan_only");

    let ht = report.harness_tax.as_ref().expect("harness_tax present");
    assert_eq!(ht.usage_provenance, "plan_only");
    assert_eq!(ht.total_rounds, 0);
    assert_eq!(ht.input_tokens, 0);
    assert_eq!(ht.cached_tokens, 0);
    assert_eq!(ht.output_tokens, 0);
    assert_eq!(ht.tool_call_count, 0);
    assert_eq!(ht.tool_failure_count, 0);
    let prefix_bytes = ht.first_round_prefix_bytes.expect("prefix bytes");
    let prompt_bytes = ht.first_round_prompt_bytes.expect("prompt bytes");
    assert!(prefix_bytes > 0);
    assert!(prompt_bytes > prefix_bytes);
    let sha = ht
        .first_round_prefix_sha256
        .as_deref()
        .expect("prefix sha256");
    assert_eq!(sha.len(), 64);
    assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(ht.first_round_plan_fingerprint.is_some());
    assert!(ht.active_tool_count.is_some());

    // Text format
    let text = format_report(&report, HeadlessOutputFormat::Text);
    assert!(text.contains("dry-run prompt plan ready"));

    // JSON format
    let json_text = format_report(&report, HeadlessOutputFormat::Json);
    let parsed: Value = serde_json::from_str(&json_text).expect("valid json");
    assert_eq!(parsed["ok"], json!(true));
    assert_eq!(
        parsed["harness_tax"]["usage_provenance"],
        json!("plan_only")
    );

    // JSONL format
    let jsonl = format_report(&report, HeadlessOutputFormat::Jsonl);
    let events: Vec<Value> = jsonl
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid jsonl line"))
        .collect();
    assert_eq!(events.first().unwrap()["event"], json!("turn_start"));
    let final_ev = events.last().unwrap();
    assert_eq!(final_ev["event"], json!("final"));
    assert_eq!(
        final_ev["payload"]["harness_tax"]["usage_provenance"],
        json!("plan_only")
    );
    assert_eq!(
        final_ev["payload"]["harness_tax"]["first_round_prefix_sha256"],
        json!(sha)
    );
}

#[tokio::test]
async fn headless_missing_gateway_exits_4() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let data = tmp.path().join("data");
    fs::create_dir_all(&ws).expect("create ws");

    let mut args = base_args(ws, data);
    args.prompt = Some("Do work".to_string());
    args.permission_mode = Some("safe_auto".to_string());

    let report = execute_headless_run_with_env(args, None, env_map(&[])).await;
    assert!(!report.ok);
    assert_eq!(report.exit_code, EXIT_GATEWAY_ERROR);
    let ht = report.harness_tax.as_ref().expect("harness_tax");
    assert_eq!(ht.usage_provenance, "none");
}

#[tokio::test]
async fn headless_config_errors_exit_5() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let data = tmp.path().join("data");
    fs::create_dir_all(&ws).expect("create ws");

    // 1. Missing prompt
    let r1 = execute_headless_run_with_env(base_args(ws.clone(), data.clone()), None, env_map(&[]))
        .await;
    assert_eq!(r1.exit_code, EXIT_CONFIG_ERROR);

    // 2. Whitespace prompt
    let mut a2 = base_args(ws.clone(), data.clone());
    a2.prompt = Some("  \t\n ".to_string());
    assert_eq!(
        execute_headless_run_with_env(a2, None, env_map(&[]))
            .await
            .exit_code,
        EXIT_CONFIG_ERROR
    );

    // 3. Conflicting --prompt and --prompt-file
    let prompt_file = tmp.path().join("p.txt");
    fs::write(&prompt_file, "hello").expect("write prompt");
    let mut a3 = base_args(ws.clone(), data.clone());
    a3.prompt = Some("hello".to_string());
    a3.prompt_file = Some(prompt_file);
    assert_eq!(
        execute_headless_run_with_env(a3, None, env_map(&[]))
            .await
            .exit_code,
        EXIT_CONFIG_ERROR
    );

    // 4. Invalid permission mode
    let mut a4 = base_args(ws.clone(), data.clone());
    a4.prompt = Some("hi".to_string());
    a4.permission_mode = Some("super_root".to_string());
    assert_eq!(
        execute_headless_run_with_env(a4, None, env_map(&[]))
            .await
            .exit_code,
        EXIT_CONFIG_ERROR
    );

    // 5. --max-rounds 0
    let mut a5 = base_args(ws.clone(), data.clone());
    a5.prompt = Some("hi".to_string());
    a5.max_rounds = Some(0);
    assert_eq!(
        execute_headless_run_with_env(a5, None, env_map(&[]))
            .await
            .exit_code,
        EXIT_CONFIG_ERROR
    );

    // 6. --timeout-secs 0
    let mut a6 = base_args(ws.clone(), data.clone());
    a6.prompt = Some("hi".to_string());
    a6.timeout_secs = Some(0);
    assert_eq!(
        execute_headless_run_with_env(a6, None, env_map(&[]))
            .await
            .exit_code,
        EXIT_CONFIG_ERROR
    );

    // 7. Malformed .soma/config.json
    let bad_ws = tmp.path().join("bad-ws");
    fs::create_dir_all(bad_ws.join(".soma")).expect("mkdir .soma");
    fs::write(bad_ws.join(".soma").join("config.json"), "{ not valid json").expect("write bad cfg");
    let mut a7 = base_args(bad_ws, data);
    a7.prompt = Some("hi".to_string());
    assert_eq!(
        execute_headless_run_with_env(a7, None, env_map(&[]))
            .await
            .exit_code,
        EXIT_CONFIG_ERROR
    );
}

#[tokio::test]
async fn headless_approval_blocked_exits_2() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let data = tmp.path().join("data");
    fs::create_dir_all(&ws).expect("create ws");
    let protected = ws.join("protected.txt");
    let initial = "do not modify\n";
    fs::write(&protected, initial).expect("seed");

    let (addr, _hits, srv) = spawn_mock_openai(
        vec![MockSseReply::tool_call(
            "call_write_1",
            "write_file",
            json!({ "path": "protected.txt", "content": "overwritten" }),
            120,
            20,
            18,
        )],
        false,
    )
    .await;

    let endpoint = format!("http://{addr}/v1");
    let mut args = base_args(ws, data);
    args.session = Some("approval-block-test".to_string());
    args.permission_mode = Some("safe_auto".to_string());
    args.prompt = Some("Overwrite protected.txt".to_string());

    let report = execute_headless_run_with_env(
        args,
        None,
        env_map(&[
            ("SOMA_PROVIDER_ID", "openai"),
            ("SOMA_ENDPOINT_URL", &endpoint),
            ("SOMA_MODEL", "mock-bench-model"),
        ]),
    )
    .await;
    srv.abort();

    assert!(!report.ok);
    assert_eq!(report.exit_code, EXIT_APPROVAL_BLOCKED);
    assert_eq!(fs::read_to_string(&protected).expect("read"), initial);
    let ht = report.harness_tax.as_ref().expect("harness_tax");
    assert_eq!(ht.usage_provenance, "simulated_mock_server");
    assert_eq!(ht.total_rounds, 1);
}

#[tokio::test]
async fn headless_max_rounds_exceeded_exits_3() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let data = tmp.path().join("data");
    fs::create_dir_all(&ws).expect("create ws");
    fs::write(ws.join("VERSION"), "1.0.0\n").expect("seed");

    let (addr, hits, srv) = spawn_mock_openai(
        vec![MockSseReply::tool_call(
            "call_loop",
            "read_file",
            json!({ "path": "VERSION" }),
            100,
            0,
            12,
        )],
        true,
    )
    .await;

    let endpoint = format!("http://{addr}/v1");
    let mut args = base_args(ws, data);
    args.session = Some("max-rounds-test".to_string());
    args.permission_mode = Some("safe_auto".to_string());
    args.max_rounds = Some(1);
    args.prompt = Some("Keep reading VERSION forever".to_string());

    let report = execute_headless_run_with_env(
        args,
        None,
        env_map(&[
            ("SOMA_PROVIDER_ID", "local-test"),
            ("SOMA_ENDPOINT_URL", &endpoint),
            ("SOMA_MODEL", "mock-bench-model"),
        ]),
    )
    .await;
    srv.abort();

    assert!(!report.ok);
    assert_eq!(report.exit_code, EXIT_LIMIT_EXCEEDED);
    assert!(
        report
            .error
            .as_deref()
            .unwrap_or("")
            .contains("max tool rounds"),
        "unexpected error: {:?}",
        report.error
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let ht = report.harness_tax.as_ref().expect("harness_tax");
    assert_eq!(ht.tool_call_count, 1);
    assert_eq!(ht.total_rounds, 2);
    assert_eq!(ht.usage_provenance, "simulated_mock_server");
}

#[tokio::test]
async fn headless_timeout_exceeded_exits_3() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let data = tmp.path().join("data");
    fs::create_dir_all(&ws).expect("create ws");

    let (addr, _hits, srv) = spawn_mock_openai(
        vec![MockSseReply::text("too slow", 10, 0, 5).delayed(Duration::from_secs(3))],
        false,
    )
    .await;

    let endpoint = format!("http://{addr}/v1");
    let mut args = base_args(ws, data);
    args.session = Some("timeout-test".to_string());
    args.permission_mode = Some("safe_auto".to_string());
    args.timeout_secs = Some(1);
    args.prompt = Some("Wait for slow response".to_string());

    let report = execute_headless_run_with_env(
        args,
        None,
        env_map(&[
            ("SOMA_PROVIDER_ID", "local-test"),
            ("SOMA_ENDPOINT_URL", &endpoint),
            ("SOMA_MODEL", "mock-bench-model"),
        ]),
    )
    .await;
    srv.abort();

    assert!(!report.ok);
    assert_eq!(report.exit_code, EXIT_LIMIT_EXCEEDED);
    assert!(
        report.error.as_deref().unwrap_or("").contains("timed out"),
        "unexpected error: {:?}",
        report.error
    );
    let ht = report.harness_tax.as_ref().expect("harness_tax");
    assert!(ht.wall_clock_ms >= 900);
    assert_eq!(ht.usage_provenance, "simulated_mock_server");
}

#[tokio::test]
async fn headless_multi_round_harnesstax_and_provenance_honesty() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let data = tmp.path().join("data");
    fs::create_dir_all(&ws).expect("create ws");
    fs::write(ws.join("info.txt"), "alpha-value\n").expect("seed");

    let (addr, hits, srv) = spawn_mock_openai(
        vec![
            MockSseReply::tool_call("c1", "read_file", json!({ "path": "info.txt" }), 100, 0, 20),
            MockSseReply::tool_call(
                "c2",
                "read_file",
                json!({ "path": "missing.txt" }),
                150,
                90,
                25,
            ),
            MockSseReply::text(
                "Found alpha-value; missing.txt does not exist.",
                200,
                150,
                30,
            ),
        ],
        false,
    )
    .await;

    let endpoint = format!("http://{addr}/v1");
    let mut args = base_args(ws, data);
    args.session = Some("multi-round-ht".to_string());
    args.permission_mode = Some("safe_auto".to_string());
    args.prompt = Some("Read info.txt and missing.txt then summarize.".to_string());

    // Attempt to spoof real_provider_receipt against a loopback mock server; must stay simulated_mock_server.
    let report = execute_headless_run_with_env(
        args,
        None,
        env_map(&[
            ("SOMA_PROVIDER_ID", "openai"),
            ("SOMA_ENDPOINT_URL", &endpoint),
            ("SOMA_MODEL", "mock-bench-model"),
            ("SOMA_USAGE_PROVENANCE", "real_provider_receipt"),
        ]),
    )
    .await;
    srv.abort();

    assert!(report.ok, "unexpected error: {:?}", report.error);
    assert_eq!(report.exit_code, EXIT_OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    let ht = report.harness_tax.as_ref().expect("harness_tax");
    assert_eq!(ht.total_rounds, 3);
    assert_eq!(ht.input_tokens, 450);
    assert_eq!(ht.cached_tokens, 240);
    assert_eq!(ht.output_tokens, 75);
    assert_eq!(ht.tool_call_count, 2);
    assert_eq!(ht.tool_failure_count, 1);
    let expected_hit = (240.0 / 450.0) * 100.0;
    let actual_hit = ht.cache_hit_rate_pct.expect("cache_hit_rate_pct");
    assert!(
        (actual_hit - expected_hit).abs() < 1e-6,
        "expected {expected_hit}, got {actual_hit}"
    );
    assert_eq!(ht.usage_provenance, "simulated_mock_server");
    assert!(ht.first_round_prefix_bytes.unwrap_or(0) > 0);
    assert!(ht.first_round_prompt_bytes.unwrap_or(0) > ht.first_round_prefix_bytes.unwrap_or(0));

    let first_plan_ev = report
        .events
        .iter()
        .find(|e| e.event == "prompt_plan")
        .expect("prompt_plan event");
    assert_eq!(
        ht.first_round_prefix_sha256.as_deref(),
        first_plan_ev.payload["prefix_sha256"].as_str()
    );

    // Ensure usage_call events are not duplicated by turn_round_completed.
    let usage_call_events = report
        .events
        .iter()
        .filter(|e| e.event == "usage_call")
        .count();
    assert_eq!(usage_call_events, 3);
    let round_completed_events = report
        .events
        .iter()
        .filter(|e| e.event == "turn_round_completed")
        .count();
    assert_eq!(round_completed_events, 3);
}

#[test]
fn headless_report_backward_compat_without_harness_tax() {
    let legacy_json = json!({
        "ok": true,
        "exit_code": 0,
        "dry_run": false,
        "session_id": "legacy-1",
        "model_id": "gpt-4o-mini",
        "permission_mode": "safe_auto",
        "output_text": "done",
        "events": []
    });
    let report: HeadlessRunReport =
        serde_json::from_value(legacy_json).expect("deserialize legacy report");
    assert!(report.ok);
    assert!(report.harness_tax.is_none());
}
