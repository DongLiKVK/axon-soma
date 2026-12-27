//! Offline E2E tests for subagent failure-lineage JSONL persistence and trajectory reflection.
//!
//! Uses a local loopback HTTP/1.1 mock daemon bound to `127.0.0.1:0` (never touches `:4771`).

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axon_budget::BudgetLimits;
use axon_memory::GateFailureReason;
use axon_protocol::TrustTier;
use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    AxonEngineConfig, BridgeConfig, CreateSessionRequest, InvokeToolRequest, SessionBridge,
    SomaFailureCategory, classify_remote_job_failure,
};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Default)]
struct MockState {
    next_seq: u64,
    wait_results: HashMap<String, Value>,
    status_sequences: HashMap<String, VecDeque<Value>>,
    last_status: HashMap<String, Value>,
}

struct MockPoolServer {
    addr: SocketAddr,
    state: Arc<Mutex<MockState>>,
    task: JoinHandle<()>,
}

impl MockPoolServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let state = Arc::new(Mutex::new(MockState::default()));
        let state_srv = Arc::clone(&state);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = Arc::clone(&state_srv);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&st);
                        async move { handle_request(st, req).await }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        Self { addr, state, task }
    }

    fn engine_config(&self) -> AxonEngineConfig {
        AxonEngineConfig {
            base_url: format!("http://{}", self.addr),
            mcp_token: None,
            timeout_ms: 5_000,
        }
    }

    fn set_wait_result(&self, job_id: &str, result: Value) {
        self.state
            .lock()
            .expect("lock")
            .wait_results
            .insert(job_id.to_string(), result);
    }

    fn push_status_sequence(&self, job_id: &str, items: Vec<Value>) {
        self.state
            .lock()
            .expect("lock")
            .status_sequences
            .insert(job_id.to_string(), VecDeque::from(items));
    }
}

impl Drop for MockPoolServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_request(
    state: Arc<Mutex<MockState>>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let raw = req.into_body().collect().await.expect("body").to_bytes();
    let rpc: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);

    let (code, body) = match (method, path.as_str()) {
        (Method::POST, "/mcp") => handle_mcp(state, rpc),
        _ => (StatusCode::NOT_FOUND, json!({ "ok": false })),
    };
    let bytes = serde_json::to_vec(&body).expect("json");
    Ok(Response::builder()
        .status(code)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .expect("resp"))
}

fn handle_mcp(state: Arc<Mutex<MockState>>, rpc: Value) -> (StatusCode, Value) {
    let tool = rpc["params"]["name"].as_str().unwrap_or("");
    let args = &rpc["params"]["arguments"];
    let mut guard = state.lock().expect("lock");
    let structured = match tool {
        "axon_dispatch" => {
            guard.next_seq += 1;
            let jid = format!("job_{}", guard.next_seq);
            json!({
                "ok": true,
                "jobId": jid,
                "status": "running",
                "slotId": "free_slot_1",
                "maxCostTier": args["maxCostTier"].as_str().unwrap_or("free_pool")
            })
        }
        "axon_wait" => {
            let ids: Vec<String> = args["jobIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let ready: Vec<Value> = ids
                .iter()
                .map(|id| {
                    guard.wait_results.get(id).cloned().unwrap_or_else(|| {
                        json!({
                            "jobId": id,
                            "status": "completed",
                            "result": { "fullText": "ok" }
                        })
                    })
                })
                .collect();
            json!({
                "ok": true,
                "timedOut": false,
                "ready": ready,
                "pending": []
            })
        }
        "axon_job_status" => {
            let jid = args["jobId"].as_str().unwrap_or("unknown").to_string();
            let next = guard
                .status_sequences
                .get_mut(&jid)
                .and_then(VecDeque::pop_front);
            match next {
                Some(v) => {
                    guard.last_status.insert(jid.clone(), v.clone());
                    v
                }
                None => guard
                    .last_status
                    .get(&jid)
                    .cloned()
                    .unwrap_or_else(|| json!({ "jobId": jid, "status": "running" })),
            }
        }
        other => {
            return (
                StatusCode::OK,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": format!("unknown tool: {other}") }]
                    }
                }),
            );
        }
    };
    (
        StatusCode::OK,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "isError": false,
                "structuredContent": structured
            }
        }),
    )
}

fn open_bridge(tmp: &TempDir, ws: &Path, server: &MockPoolServer) -> SessionBridge {
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(ws.to_path_buf()),
        gateway: None,
        engine: Some(server.engine_config()),
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge");
    bridge
        .create_session(CreateSessionRequest {
            session_id: "sess-s2".to_string(),
            model_id: "test-model".to_string(),
            provider_id: "test-provider".to_string(),
            timestamp_ms: 1_000,
        })
        .expect("create session");
    bridge
}

async fn delegate_job(bridge: &SessionBridge, owned_files: &[&str], ts: u64) -> String {
    let res = bridge
        .invoke_tool_async(
            "sess-s2",
            InvokeToolRequest {
                tool_name: "delegate_subagent".to_string(),
                arguments: json!({
                    "prompt": "update target module",
                    "role": "writer",
                    "owned_files": owned_files,
                    "async_mode": true
                }),
                timestamp_ms: ts,
            },
        )
        .await
        .expect("delegate");
    assert_eq!(res.status, "executed");
    let preview = res.result.expect("result").output["preview"]
        .as_str()
        .expect("preview")
        .to_string();
    let val: Value = serde_json::from_str(&preview).expect("json");
    val["job_id"].as_str().expect("job_id").to_string()
}

async fn wait_job(bridge: &SessionBridge, job_id: &str, ts: u64) {
    let res = bridge
        .invoke_tool_async(
            "sess-s2",
            InvokeToolRequest {
                tool_name: "wait_subagent".to_string(),
                arguments: json!({
                    "job_ids": [job_id],
                    "mode": "all",
                    "timeout_ms": 5_000
                }),
                timestamp_ms: ts,
            },
        )
        .await
        .expect("wait");
    assert_eq!(res.status, "executed");
}

async fn poll_status(bridge: &SessionBridge, job_id: &str, ts: u64) {
    let res = bridge
        .invoke_tool_async(
            "sess-s2",
            InvokeToolRequest {
                tool_name: "subagent_status".to_string(),
                arguments: json!({ "job_id": job_id }),
                timestamp_ms: ts,
            },
        )
        .await
        .expect("status");
    assert_eq!(res.status, "executed");
}

#[test]
fn classify_remote_job_failure_covers_all_categories() {
    assert_eq!(
        classify_remote_job_failure("timed_out", &json!({})),
        SomaFailureCategory::Timeout
    );
    assert_eq!(
        classify_remote_job_failure("failed", &json!({ "output_truncated": true })),
        SomaFailureCategory::ContextTruncated
    );
    assert_eq!(
        classify_remote_job_failure(
            "failed",
            &json!({ "error": "file lock conflict on foo.rs" })
        ),
        SomaFailureCategory::LockContention
    );
    assert_eq!(
        classify_remote_job_failure("failed", &json!({ "error": "L0 security sandbox denied" })),
        SomaFailureCategory::SandboxDenied
    );
    assert_eq!(
        classify_remote_job_failure("failed", &json!({ "failure_reason": "empty_receipt" })),
        SomaFailureCategory::EmptyReceipt
    );
    assert_eq!(
        classify_remote_job_failure("failed", &json!({ "error": "invalid json parse error" })),
        SomaFailureCategory::ProtocolError
    );
    assert_eq!(
        classify_remote_job_failure("failed", &json!({ "error": "unexpected crash" })),
        SomaFailureCategory::Other
    );
}

#[tokio::test]
async fn wait_subagent_appends_redacted_lineage_jsonl_matching_archive_contract() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("ws");

    // Verify env-override helper without mutating global process environment.
    assert_eq!(
        SessionBridge::resolve_failure_lineage_path_with_env(&ws, None),
        ws.join(".soma")
            .join("traces")
            .join("axon-failure-lineage.jsonl")
    );
    assert_eq!(
        SessionBridge::resolve_failure_lineage_path_with_env(&ws, Some("   ")),
        ws.join(".soma")
            .join("traces")
            .join("axon-failure-lineage.jsonl")
    );
    let custom = tmp.path().join("custom.jsonl");
    assert_eq!(
        SessionBridge::resolve_failure_lineage_path_with_env(&ws, custom.to_str()),
        custom
    );

    let srv = MockPoolServer::start().await;
    let bridge = open_bridge(&tmp, &ws, &srv);
    let jid = delegate_job(&bridge, &["crates\\soma-core\\src\\engine\\client.rs"], 10).await;

    let fake_bearer = ["eyJhbGciOiJIUzI1NiJ9", "secretpayload", "sig"].join(".");
    let fake_sk = ["sk", "proj", "secretkey123456789"].join("-");
    let fake_tk = ["tk", "localtoken987654"].join("_");
    let fake_api_key = "my_hidden_api_key_42";
    srv.set_wait_result(
        &jid,
        json!({
            "jobId": jid,
            "status": "failed",
            "requestId": "req-abc",
            "slotId": "free_slot_1",
            "model": "qwen-coder-free",
            "failure_signature": format!("sandbox_denied\r\n{fake_sk}"),
            "failure_reason": format!(
                "L0 sandbox denied; Authorization: Bearer {fake_bearer}; api_key={fake_api_key}; {fake_tk}"
            ),
            "summary": format!("failed\nBearer {fake_bearer}\n{fake_sk}")
        }),
    );

    wait_job(&bridge, &jid, 20).await;

    let lineage_path = ws
        .join(".soma")
        .join("traces")
        .join("axon-failure-lineage.jsonl");
    let raw = fs::read_to_string(&lineage_path).expect("read lineage jsonl");
    for secret in [
        fake_bearer.as_str(),
        fake_sk.as_str(),
        fake_tk.as_str(),
        fake_api_key,
    ] {
        assert!(!raw.contains(secret), "secret leaked: {secret}");
    }
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 1);

    let obj: Value = serde_json::from_str(lines[0]).expect("valid jsonl line");
    assert_eq!(obj["schemaVersion"], 1);
    assert_eq!(obj["source"], "axon-soma");
    assert_eq!(obj["failureClass"], "sandbox_denied");
    assert_eq!(obj["targetModule"], "crates/soma-core/src/engine/client.rs");
    assert_eq!(obj["requestId"], "req-abc");
    assert_eq!(obj["slotId"], "free_slot_1");
    assert_eq!(obj["model"], "qwen-coder-free");
    for key in [
        "failureSignature",
        "failureReason",
        "summary",
        "sanitizedSummary",
        "occurredAtMs",
        "createdAtMs",
    ] {
        assert!(obj.get(key).is_some(), "missing key {key}");
    }
    assert!(!obj["summary"].as_str().unwrap_or("").contains('\n'));
}

#[tokio::test]
async fn subagent_status_polling_is_idempotent_for_lineage_and_trajectory() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("ws");

    let srv = MockPoolServer::start().await;
    let bridge = open_bridge(&tmp, &ws, &srv);
    let jid = delegate_job(&bridge, &["crates/soma-core/src/bridge/tools.rs"], 10).await;

    srv.push_status_sequence(
        &jid,
        vec![
            json!({ "jobId": jid, "status": "running" }),
            json!({
                "jobId": jid,
                "status": "timed_out",
                "error": "worker timed out after 30s"
            }),
        ],
    );

    let lineage_path = ws
        .join(".soma")
        .join("traces")
        .join("axon-failure-lineage.jsonl");
    poll_status(&bridge, &jid, 11).await;
    assert!(
        !lineage_path.exists(),
        "running status must not write JSONL"
    );

    for ts in [12, 13, 14] {
        poll_status(&bridge, &jid, ts).await;
    }

    let raw = fs::read_to_string(&lineage_path).expect("read jsonl");
    assert_eq!(
        raw.lines().count(),
        1,
        "repeated terminal polls must write once"
    );

    let report = bridge
        .finalize_session_reflection("sess-s2", 20)
        .expect("reflection");
    assert_eq!(report.additional_events_count, 1);
    assert!(!report.promoted_to_long_term_memory);
}

#[tokio::test]
async fn repeated_subagent_failures_and_recovery_distill_candidate_without_trust_elevation() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("ws");

    let srv = MockPoolServer::start().await;
    let bridge = open_bridge(&tmp, &ws, &srv);
    let owned = ["crates/soma-core/src/engine/client.rs"];

    let j1 = delegate_job(&bridge, &owned, 10).await;
    srv.set_wait_result(
        &j1,
        json!({
            "jobId": j1,
            "status": "timed_out",
            "failure_signature": "worker timeout on request",
            "error": "timed out waiting for slot"
        }),
    );
    wait_job(&bridge, &j1, 11).await;

    // Succeed before the 2-failure circuit breaker opens so we verify recovery + reset.
    let j2 = delegate_job(&bridge, &owned, 20).await;
    srv.set_wait_result(
        &j2,
        json!({
            "jobId": j2,
            "status": "completed",
            "result": { "fullText": "retry succeeded" }
        }),
    );
    wait_job(&bridge, &j2, 21).await;

    let j3 = delegate_job(&bridge, &owned, 30).await;
    srv.set_wait_result(
        &j3,
        json!({
            "jobId": j3,
            "status": "timed_out",
            "failure_signature": "worker timeout on request",
            "error": "timed out waiting for slot"
        }),
    );
    wait_job(&bridge, &j3, 31).await;

    let lineage_path = ws
        .join(".soma")
        .join("traces")
        .join("axon-failure-lineage.jsonl");
    let raw = fs::read_to_string(&lineage_path).expect("read jsonl");
    assert_eq!(
        raw.lines().count(),
        2,
        "only failed jobs append failure JSONL"
    );

    let report = bridge
        .finalize_session_reflection("sess-s2", 40)
        .expect("reflection");
    assert!(!report.promoted_to_long_term_memory);
    let cand = report
        .candidates
        .iter()
        .find(|c| c.topic == "evolved:delegate_subagent:timeout")
        .expect("distilled timeout candidate");
    assert_eq!(cand.occurrence_count, 3);
    assert_eq!(cand.recovery_count, 1);
    assert_eq!(cand.source_trust_tier, TrustTier::Tool);
    assert!(cand.max_allowed_trust_tier < TrustTier::User);

    let verdict = bridge
        .evaluate_evolved_candidate_gate(&cand.candidate_id, TrustTier::User, &[])
        .expect("gate eval");
    assert!(!verdict.passed);
    assert!(
        verdict
            .failures
            .iter()
            .any(|f| matches!(f, GateFailureReason::TrustTierElevationBlocked))
    );
}
