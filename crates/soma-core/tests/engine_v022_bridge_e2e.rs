use std::convert::Infallible;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    AxonEngineClient, AxonEngineConfig, CommandOutput, EmergencyStopItemState,
    EmergencyStopRequest, EmergencyStopTarget, ResourceProfileMode, SomaFailureCategory,
    SomaFailureLineageEvent, UsageCallsFilter, UsageSummaryQuery, append_failure_lineage_jsonl,
    fetch_usage_calls, fetch_usage_calls_bounded, fetch_usage_summary, get_resource_profile,
    invoke_emergency_stop, invoke_emergency_stop_with, parse_emergency_stop_output,
    redact_sensitive_text, set_resource_profile,
};
use tempfile::TempDir;
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path_and_query: String,
    auth: Option<String>,
    body: Value,
}

type MockResponder = Arc<dyn Fn(&RecordedReq) -> (StatusCode, Vec<u8>) + Send + Sync>;

struct MockServer {
    addr: std::net::SocketAddr,
    recorded: Arc<Mutex<Vec<RecordedReq>>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start(responder: MockResponder) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_srv = Arc::clone(&recorded);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let rec = Arc::clone(&rec_srv);
                let resp_fn = Arc::clone(&responder);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let rec = Arc::clone(&rec);
                        let resp_fn = Arc::clone(&resp_fn);
                        async move {
                            let method = req.method().to_string();
                            let path_and_query = req
                                .uri()
                                .path_and_query()
                                .map(|pq| pq.as_str().to_string())
                                .unwrap_or_else(|| req.uri().path().to_string());
                            let auth = req
                                .headers()
                                .get(AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            let raw_body =
                                req.into_body().collect().await.expect("body").to_bytes();
                            let body = serde_json::from_slice(&raw_body).unwrap_or(Value::Null);
                            let entry = RecordedReq {
                                method,
                                path_and_query,
                                auth,
                                body,
                            };
                            let (status, payload) = resp_fn(&entry);
                            rec.lock().expect("lock").push(entry);
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(payload)))
                                    .expect("response"),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        Self {
            addr,
            recorded,
            task,
        }
    }

    fn client(&self, token: Option<&str>) -> AxonEngineClient {
        AxonEngineClient::new(AxonEngineConfig {
            base_url: format!("http://{}", self.addr),
            mcp_token: token.map(str::to_string),
            timeout_ms: 5_000,
        })
        .expect("client")
    }

    fn requests(&self) -> Vec<RecordedReq> {
        self.recorded.lock().expect("lock").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn json_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).expect("serialize")
}

#[tokio::test]
async fn usage_calls_and_summary_happy_path_and_query_encoding() {
    let server = MockServer::start(Arc::new(|req| {
        if req.path_and_query.starts_with("/api/usage/calls") {
            (
                StatusCode::OK,
                json_bytes(&json!({
                    "ok": true,
                    "total": 1,
                    "limit": 10,
                    "offset": 5,
                    "hasMore": true,
                    "nextCursor": "2000:req_2",
                    "filters": { "slotId": "slot-a" },
                    "calls": [{
                        "requestId": "req_1",
                        "runId": "run_1",
                        "slotId": "slot-a",
                        "backendKind": "openai_http",
                        "family": "openai",
                        "model": "gpt-test",
                        "costTier": "free_pool",
                        "status": "completed",
                        "rawStatus": "ok",
                        "createdAtMs": 2000,
                        "finishedAtMs": 2150,
                        "latencyMs": 150,
                        "promptTokens": 100,
                        "uncachedPromptTokens": 40,
                        "cachedPromptTokens": 60,
                        "completionTokens": 20,
                        "totalTokens": 120,
                        "cacheHitRate": 0.6,
                        "cacheHitRatePct": 60.0,
                        "costKnown": true,
                        "costUnit": "usd_micros",
                        "costAmount": 12,
                        "emptyOutput": false,
                        "redactionHits": 1,
                        "timings": { "queueMs": 10 }
                    }]
                })),
            )
        } else {
            (
                StatusCode::OK,
                json_bytes(&json!({
                    "ok": true,
                    "filters": { "slotId": "slot-a" },
                    "global": {
                        "calls": 4,
                        "completed": 3,
                        "failed": 1,
                        "running": 0,
                        "cancelled": 0,
                        "successRate": 0.75,
                        "promptTokens": 1000,
                        "uncachedPromptTokens": 500,
                        "cachedPromptTokens": 500,
                        "completionTokens": 160,
                        "totalTokens": 1160,
                        "tokenKnownCalls": 4,
                        "cacheKnownCalls": 4,
                        "cacheHitRate": 0.5,
                        "cacheHitRatePct": 50.0,
                        "costKnownCalls": 3,
                        "costUnknownCalls": 1,
                        "knownCostByUnit": { "usd_micros": 40, "credits": 4 },
                        "avgLatencyMs": 450,
                        "p50LatencyMs": 200,
                        "p95LatencyMs": 1000
                    },
                    "bySlot": {
                        "slot-a": {
                            "calls": 2, "completed": 2, "failed": 0, "running": 0, "cancelled": 0,
                            "successRate": 1.0, "promptTokens": 400, "uncachedPromptTokens": 200,
                            "cachedPromptTokens": 200, "completionTokens": 70, "totalTokens": 470,
                            "tokenKnownCalls": 2, "cacheKnownCalls": 2, "cacheHitRate": 0.5,
                            "cacheHitRatePct": 50.0, "costKnownCalls": 2, "costUnknownCalls": 0,
                            "knownCostByUnit": { "usd_micros": 40 },
                            "avgLatencyMs": 150, "p50LatencyMs": 100, "p95LatencyMs": 200
                        }
                    },
                    "byModel": {
                        "gpt-test": {
                            "calls": 4, "completed": 3, "failed": 1, "running": 0, "cancelled": 0,
                            "successRate": 0.75, "promptTokens": 1000, "uncachedPromptTokens": 500,
                            "cachedPromptTokens": 500, "completionTokens": 160, "totalTokens": 1160,
                            "tokenKnownCalls": 4, "cacheKnownCalls": 4, "cacheHitRate": 0.5,
                            "cacheHitRatePct": 50.0, "costKnownCalls": 3, "costUnknownCalls": 1,
                            "knownCostByUnit": { "usd_micros": 40, "credits": 4 },
                            "avgLatencyMs": 450, "p50LatencyMs": 200, "p95LatencyMs": 1000
                        }
                    }
                })),
            )
        }
    }))
    .await;

    let client = server.client(Some("test-token-123"));
    let page = fetch_usage_calls(
        &client,
        &UsageCallsFilter {
            limit: Some(10),
            offset: Some(5),
            cursor: Some("2000:req_1".into()),
            slot_id: Some("slot-a".into()),
            model: Some("gpt-test".into()),
            status: Some("completed".into()),
            since_ms: Some(1000),
            until_ms: Some(3000),
        },
    )
    .await
    .expect("usage calls");

    assert!(page.ok);
    assert_eq!(page.total, 1);
    assert_eq!(page.next_cursor.as_deref(), Some("2000:req_2"));
    assert_eq!(page.calls[0].request_id, "req_1");
    assert_eq!(page.calls[0].cached_prompt_tokens, Some(60));
    assert_eq!(page.calls[0].cost_unit.as_deref(), Some("usd_micros"));

    let summary = fetch_usage_summary(
        &client,
        &UsageSummaryQuery {
            slot_id: Some("slot-a".into()),
            since_ms: Some(1000),
            until_ms: Some(5000),
        },
    )
    .await
    .expect("usage summary");
    assert_eq!(summary.global.calls, 4);
    assert_eq!(summary.global.known_cost_by_unit["usd_micros"], 40);
    assert_eq!(summary.global.known_cost_by_unit["credits"], 4);
    assert_eq!(summary.global.p50_latency_ms, Some(200));
    assert_eq!(summary.global.p95_latency_ms, Some(1000));
    assert_eq!(summary.by_slot["slot-a"].cache_hit_rate_pct, Some(50.0));
    assert_eq!(summary.by_model["gpt-test"].prompt_tokens, 1000);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].auth.as_deref(), Some("Bearer test-token-123"));
    assert!(reqs[0].path_and_query.contains("cursor=2000%3Areq_1"));
    assert!(reqs[0].path_and_query.contains("slotId=slot-a"));
    assert!(reqs[0].path_and_query.contains("sinceMs=1000"));
    assert!(reqs[0].path_and_query.contains("untilMs=3000"));
    assert!(reqs[1].path_and_query.starts_with("/api/usage/summary?"));
    assert!(reqs[1].path_and_query.contains("slotId=slot-a"));
}

#[tokio::test]
async fn usage_endpoints_fail_closed_on_oversized_truncated_and_error_responses() {
    let server = MockServer::start(Arc::new(|req| match req.path_and_query.as_str() {
        "/api/usage/calls?limit=1" => (StatusCode::OK, b"{\"ok\":true,\"total\":1,\"limit\":1,\"offset\":0,\"hasMore\":false,\"calls\":[{\"requestId\":\"r1\",\"slotId\":\"s\",\"model\":\"m\",\"status\":\"ok\",\"createdAtMs\":1}]}".to_vec()),
        "/api/usage/calls?limit=2" => (StatusCode::OK, b"{\"ok\":true,\"total\":1,\"calls\":[".to_vec()),
        "/api/usage/calls?limit=3" => (StatusCode::OK, b"not-json-at-all".to_vec()),
        "/api/usage/calls?limit=4" => (StatusCode::OK, json_bytes(&json!({"ok": false, "total": 0, "limit": 4, "offset": 0, "hasMore": false, "calls": []}))),
        "/api/usage/calls?limit=5" => (StatusCode::INTERNAL_SERVER_ERROR, format!("boom {}", ["sk", "proj", "secret1234567890"].join("-")).into_bytes()),
        "/api/usage/summary" => (StatusCode::OK, b"{\"ok\":true,\"global\":{".to_vec()),
        _ => (StatusCode::BAD_REQUEST, b"bad".to_vec()),
    }))
    .await;

    let client = server.client(None);

    // Oversized body rejected (Content-Length check).
    let err = fetch_usage_calls_bounded(
        &client,
        &UsageCallsFilter {
            limit: Some(1),
            ..Default::default()
        },
        64,
    )
    .await
    .expect_err("oversized must fail");
    assert!(err.to_string().contains("exceeds limit"));

    // Truncated, malformed, ok=false, and HTTP 500 fail closed (and redact secrets in errors).
    for limit in [2, 3, 4, 5] {
        let res = fetch_usage_calls(
            &client,
            &UsageCallsFilter {
                limit: Some(limit),
                ..Default::default()
            },
        )
        .await;
        assert!(res.is_err(), "expected error for limit={limit}");
        if limit == 5 {
            assert!(
                !res.unwrap_err()
                    .to_string()
                    .contains(&["sk", "proj", "secret"].join("-"))
            );
        }
    }

    assert!(
        fetch_usage_summary(&client, &UsageSummaryQuery::default())
            .await
            .is_err()
    );

    // Client-side validation fails before hitting server.
    assert!(
        fetch_usage_calls(
            &client,
            &UsageCallsFilter {
                limit: Some(0),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );
    assert!(
        fetch_usage_calls(
            &client,
            &UsageCallsFilter {
                since_ms: Some(200),
                until_ms: Some(100),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );

    // Streaming/chunked body without Content-Length exceeding limit must abort.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            let payload = "x".repeat(256);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{payload}\r\n0\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let chunk_client = AxonEngineClient::new(AxonEngineConfig {
        base_url: format!("http://{addr}"),
        mcp_token: None,
        timeout_ms: 5_000,
    })
    .expect("client");
    let chunk_err = fetch_usage_calls_bounded(&chunk_client, &UsageCallsFilter::default(), 64)
        .await
        .expect_err("chunked oversized must fail");
    assert!(chunk_err.to_string().contains("exceeds limit"));
    let _ = srv.await;
}

#[tokio::test]
async fn resource_profile_get_switch_and_fail_closed() {
    let mode_state = Arc::new(Mutex::new("balanced".to_string()));
    let mode_srv = Arc::clone(&mode_state);
    let server = MockServer::start(Arc::new(move |req| {
        if req.path_and_query != "/api/resource-profile" {
            return (StatusCode::NOT_FOUND, b"{}".to_vec());
        }
        if req.method == "GET" {
            let cur = mode_srv.lock().expect("lock").clone();
            return (
                StatusCode::OK,
                json_bytes(&json!({
                    "ok": true,
                    "profile": cur,
                    "allowedProfiles": ["light", "balanced", "full"],
                    "configuredSlots": { "global": 8, "writer": 4, "cli": 2 },
                    "runnableConcurrency": { "global": 6, "writer": 3, "cli": 2 },
                    "admission": {
                        "readonly": true,
                        "heavyWriter": true,
                        "controlPlaneReserved": true,
                        "ownedFilesExclusive": true,
                        "costTierObservationalOnly": true
                    }
                })),
            );
        }
        let requested = req.body["profile"].as_str().unwrap_or("");
        let prev = {
            let mut g = mode_srv.lock().expect("lock");
            let prev = g.clone();
            if requested == "light" || requested == "balanced" || requested == "full" {
                *g = requested.to_string();
            }
            prev
        };
        (
            StatusCode::OK,
            json_bytes(&json!({
                "ok": true,
                "profile": requested,
                "previousProfile": prev,
                "allowedProfiles": ["light", "balanced", "full"],
                "configuredSlots": { "global": 8, "writer": 4, "cli": 2 },
                "runnableConcurrency": { "global": 2, "writer": 0, "cli": 0 },
                "admission": {
                    "readonly": true,
                    "heavyWriter": requested != "light",
                    "controlPlaneReserved": true,
                    "ownedFilesExclusive": true,
                    "costTierObservationalOnly": true
                }
            })),
        )
    }))
    .await;

    let client = server.client(Some("ctrl-tok"));
    let initial = get_resource_profile(&client).await.expect("get profile");
    assert_eq!(initial.profile, ResourceProfileMode::Balanced);
    assert_eq!(initial.configured_slots.global, 8);
    assert_eq!(initial.runnable_concurrency.writer, 3);
    assert!(initial.admission.owned_files_exclusive);

    for (next, prev) in [
        (ResourceProfileMode::Light, ResourceProfileMode::Balanced),
        (ResourceProfileMode::Full, ResourceProfileMode::Light),
        (ResourceProfileMode::Balanced, ResourceProfileMode::Full),
    ] {
        let updated = set_resource_profile(&client, next).await.expect("switch");
        assert_eq!(updated.profile, next);
        assert_eq!(updated.previous_profile, Some(prev));
    }

    assert!(ResourceProfileMode::parse("ultra").is_err());

    // Fail-closed: unknown profile, mismatch, ok=false, HTTP 500.
    for (status, body) in [
        (
            StatusCode::OK,
            json_bytes(
                &json!({"ok": true, "profile": "turbo", "configuredSlots": {"global":1,"writer":1,"cli":1}, "runnableConcurrency": {"global":1,"writer":1,"cli":1}, "admission": {"readonly":true,"heavyWriter":true,"controlPlaneReserved":true,"ownedFilesExclusive":true,"costTierObservationalOnly":true}}),
            ),
        ),
        (
            StatusCode::OK,
            json_bytes(
                &json!({"ok": true, "profile": "full", "configuredSlots": {"global":1,"writer":1,"cli":1}, "runnableConcurrency": {"global":1,"writer":1,"cli":1}, "admission": {"readonly":true,"heavyWriter":true,"controlPlaneReserved":true,"ownedFilesExclusive":true,"costTierObservationalOnly":true}}),
            ),
        ),
        (
            StatusCode::OK,
            json_bytes(
                &json!({"ok": false, "profile": "light", "configuredSlots": {"global":1,"writer":1,"cli":1}, "runnableConcurrency": {"global":1,"writer":1,"cli":1}, "admission": {"readonly":true,"heavyWriter":false,"controlPlaneReserved":true,"ownedFilesExclusive":true,"costTierObservationalOnly":true}}),
            ),
        ),
        (StatusCode::INTERNAL_SERVER_ERROR, b"boom".to_vec()),
    ] {
        let bad_srv = MockServer::start(Arc::new(move |_| (status, body.clone()))).await;
        let bad_client = bad_srv.client(None);
        assert!(
            set_resource_profile(&bad_client, ResourceProfileMode::Light)
                .await
                .is_err()
        );
    }
}

#[test]
fn emergency_stop_injected_runner_and_fail_closed_parsing() {
    let valid_json = json!({
        "ok": true,
        "stopped": true,
        "daemonIndependent": true,
        "dbPath": "C:/tmp/pool.sqlite",
        "summary": { "total": 1, "stopped": 1, "alreadyExited": 0, "stillAlive": 0, "unknown": 0 },
        "results": [{
            "runId": "run_abc",
            "pid": 4242,
            "expectedCreateTime": 999,
            "observedCreateTime": 999,
            "jobObjectName": "Global\\axon_job_1",
            "stopped": true,
            "state": "stopped",
            "pidReused": false,
            "activeProcessesRemaining": 0,
            "reason": "terminated"
        }]
    });

    let req = EmergencyStopRequest {
        bin_path: PathBuf::from("fake-axon"),
        target: EmergencyStopTarget::RunId("run_abc".into()),
        db_path: Some(PathBuf::from("C:/tmp/pool.sqlite")),
        timeout_ms: 2_500,
    };
    let receipt = invoke_emergency_stop_with(&req, |bin, args, timeout| {
        assert_eq!(bin, Path::new("fake-axon"));
        assert_eq!(timeout, Duration::from_millis(2_500));
        assert_eq!(
            args,
            &[
                "emergency-stop",
                "--run-id",
                "run_abc",
                "--db",
                "C:/tmp/pool.sqlite",
                "--timeout-ms",
                "2500",
                "--json"
            ]
        );
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: json_bytes(&valid_json),
            stderr: Vec::new(),
            timed_out: false,
        })
    })
    .expect("valid receipt");
    assert!(receipt.stopped);
    assert!(receipt.daemon_independent);
    assert_eq!(receipt.results[0].state, EmergencyStopItemState::Stopped);

    // Invalid JSON, non-zero exit, stillAlive > 0, timeout, and empty run_id all fail closed.
    assert!(
        parse_emergency_stop_output(&CommandOutput {
            exit_code: Some(0),
            stdout: b"{corrupt".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
        })
        .is_err()
    );
    assert!(
        parse_emergency_stop_output(&CommandOutput {
            exit_code: Some(1),
            stdout: json_bytes(&valid_json),
            stderr: Vec::new(),
            timed_out: false,
        })
        .is_err()
    );
    let still_alive = json!({
        "ok": true,
        "stopped": true,
        "daemonIndependent": true,
        "summary": { "total": 1, "stopped": 0, "alreadyExited": 0, "stillAlive": 1, "unknown": 0 },
        "results": []
    });
    assert!(
        parse_emergency_stop_output(&CommandOutput {
            exit_code: Some(0),
            stdout: json_bytes(&still_alive),
            stderr: Vec::new(),
            timed_out: false,
        })
        .is_err()
    );
    assert!(
        parse_emergency_stop_output(&CommandOutput {
            exit_code: None,
            stdout: json_bytes(&valid_json),
            stderr: Vec::new(),
            timed_out: true,
        })
        .is_err()
    );
    assert!(
        invoke_emergency_stop_with(
            &EmergencyStopRequest {
                bin_path: PathBuf::from("fake-axon"),
                target: EmergencyStopTarget::RunId("   ".into()),
                db_path: None,
                timeout_ms: 1000,
            },
            |_, _, _| unreachable!("must reject before spawning"),
        )
        .is_err()
    );
}

#[test]
fn emergency_stop_with_temp_os_stub_executable() {
    let dir = TempDir::new().expect("tempdir");

    #[cfg(windows)]
    let (ok_stub, fail_stub, slow_stub) = {
        let ok = dir.path().join("ok_stub.cmd");
        fs::write(
            &ok,
            "@echo off\r\necho {\"ok\":true,\"stopped\":true,\"daemonIndependent\":true,\"summary\":{\"total\":0,\"stopped\":0,\"alreadyExited\":0,\"stillAlive\":0,\"unknown\":0},\"results\":[]}\r\n",
        )
        .expect("write ok stub");
        let fail = dir.path().join("fail_stub.cmd");
        fs::write(
            &fail,
            "@echo off\r\necho {\"ok\":false,\"stopped\":false,\"daemonIndependent\":true,\"error\":\"denied\"}\r\nexit /b 2\r\n",
        )
        .expect("write fail stub");
        let slow = dir.path().join("slow_stub.cmd");
        fs::write(&slow, "@echo off\r\nping -n 4 127.0.0.1 >nul\r\n").expect("write slow stub");
        (ok, fail, slow)
    };

    #[cfg(not(windows))]
    let (ok_stub, fail_stub, slow_stub) = {
        use std::os::unix::fs::PermissionsExt;
        let mk = |name: &str, body: &str| {
            let p = dir.path().join(name);
            fs::write(&p, body).expect("write stub");
            let mut perms = fs::metadata(&p).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).expect("chmod");
            p
        };
        (
            mk(
                "ok_stub.sh",
                "#!/bin/sh\necho '{\"ok\":true,\"stopped\":true,\"daemonIndependent\":true,\"summary\":{\"total\":0,\"stopped\":0,\"alreadyExited\":0,\"stillAlive\":0,\"unknown\":0},\"results\":[]}'\n",
            ),
            mk(
                "fail_stub.sh",
                "#!/bin/sh\necho '{\"ok\":false,\"stopped\":false,\"daemonIndependent\":true,\"error\":\"denied\"}'\nexit 2\n",
            ),
            mk("slow_stub.sh", "#!/bin/sh\nsleep 3\n"),
        )
    };

    let ok_receipt = invoke_emergency_stop(&EmergencyStopRequest {
        bin_path: ok_stub,
        target: EmergencyStopTarget::All,
        db_path: None,
        timeout_ms: 2_000,
    })
    .expect("ok stub");
    assert!(ok_receipt.stopped);

    assert!(
        invoke_emergency_stop(&EmergencyStopRequest {
            bin_path: fail_stub,
            target: EmergencyStopTarget::All,
            db_path: None,
            timeout_ms: 2_000,
        })
        .is_err()
    );

    let timeout_err = invoke_emergency_stop(&EmergencyStopRequest {
        bin_path: slow_stub,
        target: EmergencyStopTarget::All,
        db_path: None,
        timeout_ms: 200,
    })
    .expect_err("slow stub must time out");
    assert!(timeout_err.to_string().contains("timed out"));
}

#[test]
fn failure_lineage_jsonl_redacts_secrets_and_prevents_newline_injection() {
    let dir = TempDir::new().expect("tempdir");
    let jsonl = dir.path().join("nested").join("soma_failures.jsonl");

    let fake_bearer = ["eyJhbGciOiJIUzI1NiJ9", "supersecretpayload", "sig"].join(".");
    let fake_sk = ["sk", "proj", "secret1234567890abcdef"].join("-");
    let fake_api_key = "my_secret_value_777";
    let fake_token = "another_secret_99";
    let fake_pem_hdr = ["-----BEGIN", "PRIVATE KEY-----"].join(" ");
    let fake_pem_body = ["MIIEvgIBADAN", "BgkqhkiG9w0BAQEFAAS"].join("");
    let fake_pem_end = ["-----END", "PRIVATE KEY-----"].join(" ");

    let categories = [
        SomaFailureCategory::Timeout,
        SomaFailureCategory::ContextTruncated,
        SomaFailureCategory::LockContention,
        SomaFailureCategory::SandboxDenied,
        SomaFailureCategory::EmptyReceipt,
    ];
    for (idx, cat) in categories.iter().copied().enumerate() {
        let ev = SomaFailureLineageEvent {
            schema_version: 0,
            source: String::new(),
            failure_class: cat,
            failure_signature: format!("sig_{idx}\r\n{fake_sk}"),
            failure_reason: Some(format!(
                "Authorization: Bearer {fake_bearer}; api_key={fake_api_key}; token: {fake_token}"
            )),
            target_module: Some("crates\\soma-core\\src\\engine\\v022_bridge.rs".into()),
            summary: format!(
                "failed {cat:?}\n{fake_pem_hdr}\n{fake_pem_body}\n{fake_pem_end}\nBearer {fake_bearer} {fake_sk}"
            ),
            sanitized_summary: String::new(),
            occurred_at_ms: 1_700_000_000_000 + idx as u64,
            created_at_ms: 0,
            request_id: Some(format!("req_{idx}")),
            slot_id: Some("slot-a".into()),
            model: Some("gpt-test".into()),
        };
        append_failure_lineage_jsonl(&jsonl, &ev).expect("append jsonl");
    }

    let raw = fs::read_to_string(&jsonl).expect("read jsonl");
    for secret in [
        fake_bearer.as_str(),
        fake_sk.as_str(),
        fake_api_key,
        fake_token,
        fake_pem_body.as_str(),
        fake_pem_hdr.as_str(),
    ] {
        assert!(!raw.contains(secret), "secret leaked in JSONL: {secret}");
    }

    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), categories.len());
    for line in lines {
        let obj: Value = serde_json::from_str(line).expect("valid single-line json");
        assert_eq!(obj["schemaVersion"], 1);
        assert_eq!(obj["source"], "axon-soma");
        assert_eq!(
            obj["targetModule"],
            "crates/soma-core/src/engine/v022_bridge.rs"
        );
        for key in [
            "failureClass",
            "failureSignature",
            "failureReason",
            "summary",
            "sanitizedSummary",
            "occurredAtMs",
            "createdAtMs",
        ] {
            assert!(obj.get(key).is_some(), "missing key {key}");
        }
        assert!(
            !obj["summary"].as_str().unwrap_or("").contains('\n'),
            "newline leaked into summary"
        );
    }

    // Verify UTF-8 text survives redaction intact.
    let zh_input = format!(
        "请求超时 {} {} 中文日志 {}={}",
        "Bearer", "secretXYZ", "api_key", "abc"
    );
    let zh = redact_sensitive_text(&zh_input);
    assert!(zh.contains("请求超时"));
    assert!(zh.contains("中文日志"));
    assert!(!zh.contains("secretXYZ"));
    assert!(!zh.contains("abc"));
}
