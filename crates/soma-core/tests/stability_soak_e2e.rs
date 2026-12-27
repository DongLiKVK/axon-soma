//! Black-box stability soak tests covering four production fault classes:
//! 1. Streaming SSE anomalies (premature EOF, malformed JSON, 5xx, timeout) and session recovery.
//! 2. Ephemeral loopback `:4771`-style engine unreachable/timeout/truncated HTTP honest degradation.
//! 3. Concurrent sessions, paging, truncated-tail JSONL resilience, repeated cancels, and child reaping.
//! 4. Non-UTF-8 mixed files, ultra-long multibyte lines, 128 KiB ring buffer UTF-8 bounds, and large command offload.
//!
//! All tests use local loopback mock servers (`127.0.0.1:0`) and never call real paid APIs or `:4771`/`:4780`.

use std::collections::BTreeSet;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_protocol::{ToolCallRequest, UsageProvenance};
use axon_session::SessionLedger;
use serde_json::json;
use soma_core::process_manager::{
    BackgroundProcessManager, MAX_BG_LOG_BUFFER_BYTES, ProcessExecutionLimits,
};
use soma_core::{
    AxonEngineClient, AxonEngineConfig, BridgeConfig, COMMAND_SEARCH_INLINE_BUDGET,
    CreateSessionRequest, LocalWorkspaceOps, ManagedSandboxAvailability, READ_FILE_INLINE_BUDGET,
    SandboxProfile, SessionBridge, SubmitTurnRequest, ToolLoadingMode, inline_budget_for_tool,
    truncate_head_tail, truncate_on_line_boundary,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

fn stop_sse(text: &str) -> String {
    format!(
        "data: {{\"model\":\"mock-model\",\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":32,\"completion_tokens\":8}}}}\n\ndata: [DONE]\n\n"
    )
}

fn open_bridge_with_gateway(
    data_dir: &Path,
    ws: &Path,
    endpoint: &str,
    timeout_ms: u64,
    engine: Option<AxonEngineConfig>,
) -> SessionBridge {
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(ws.to_path_buf()),
        gateway: Some(GatewayConfig {
            provider_id: "mock".to_string(),
            endpoint_url: endpoint.to_string(),
            default_model: "mock-model".to_string(),
            auth: ProviderAuth::None,
            timeout_ms,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        }),
        engine,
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

fn turn_req(content: &str, ts: u64) -> SubmitTurnRequest {
    SubmitTurnRequest {
        content: content.to_string(),
        requested_tool_names: Vec::new(),
        memory_query: None,
        dry_run: false,
        stream: true,
        max_tool_rounds: Some(2),
        timestamp_ms: ts,
        attachment_ids: Vec::new(),
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 1024];
    while let Ok(n) = stream.read(&mut tmp).await {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]);
            let content_len = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let body_have = buf.len().saturating_sub(pos + 4);
            if body_have >= content_len {
                break;
            }
        }
    }
}

fn verify_ledger_intact(data_dir: &Path, session_id: &str) -> SessionLedger {
    let path = data_dir
        .join("sessions")
        .join(format!("{session_id}.jsonl"));
    let ledger = SessionLedger::open_replay(&path).expect("ledger replay must pass sha256");
    let recs = ledger.records();
    assert!(!recs.is_empty(), "ledger must contain records");
    for (idx, rec) in recs.iter().enumerate() {
        assert_eq!(rec.seq, (idx + 1) as u64, "seq must be strictly monotonic");
    }
    ledger
}

async fn spawn_raw_sequence_server(
    raw_responses: Vec<Vec<u8>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let seq = Arc::new(AtomicUsize::new(0));
    let responses = Arc::new(raw_responses);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seq = Arc::clone(&seq);
            let responses = Arc::clone(&responses);
            tokio::spawn(async move {
                read_http_request(&mut stream).await;
                let idx = seq.fetch_add(1, Ordering::SeqCst);
                if let Some(payload) = responses.get(idx) {
                    let _ = stream.write_all(payload).await;
                    let _ = stream.flush().await;
                } else {
                    let body = stop_sse("recovered-ok");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/v1"), task)
}

async fn spawn_hanging_then_ok_server(
    hang_count: usize,
    hang_duration: Duration,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let seq = Arc::new(AtomicUsize::new(0));
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seq = Arc::clone(&seq);
            tokio::spawn(async move {
                read_http_request(&mut stream).await;
                let idx = seq.fetch_add(1, Ordering::SeqCst);
                if idx < hang_count {
                    tokio::time::sleep(hang_duration).await;
                } else {
                    let body = stop_sse("after-cancel-ok");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/v1"), task)
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist");
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains(&pid.to_string())
    }
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
    }
}

// ============================================================================
// 1. Streaming SSE anomalies & recovery
// ============================================================================

#[tokio::test]
async fn soak_01a_sse_premature_eof_fails_and_recovers() {
    // Response 1: clean Connection: close EOF after partial content without [DONE] or finish_reason.
    let partial_sse =
        "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"half-\"}}]}\n\n";
    let resp_clean_eof = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        partial_sse.len(),
        partial_sse
    )
    .into_bytes();

    // Response 2: chunked transfer truncated without terminating 0\r\n\r\n.
    let chunked_body = format!("{:x}\r\n{}\r\n", partial_sse.len(), partial_sse);
    let resp_truncated_chunked = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{}",
        chunked_body
    )
    .into_bytes();

    // Response 3: valid recovery stream.
    let ok_body = stop_sse("clean-recovery-1a");
    let resp_ok = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        ok_body.len(),
        ok_body
    )
    .into_bytes();

    let (endpoint, srv) =
        spawn_raw_sequence_server(vec![resp_clean_eof, resp_truncated_chunked, resp_ok]).await;
    let tmp = TempDir::new().expect("tmp");
    let ws = TempDir::new().expect("ws");
    let bridge = open_bridge_with_gateway(tmp.path(), ws.path(), &endpoint, 2_000, None);
    create_sess(&bridge, "soak-eof");

    let err1 = bridge
        .submit_turn("soak-eof", turn_req("first", 1_100))
        .await
        .expect_err("clean EOF without [DONE]/finish_reason must fail, not silently succeed");
    assert!(
        err1.to_string().to_lowercase().contains("premature")
            || err1.to_string().to_lowercase().contains("incomplete")
            || err1.to_string().to_lowercase().contains("truncat")
            || err1.to_string().to_lowercase().contains("sse"),
        "unexpected error for clean premature EOF: {err1}"
    );

    let err2 = bridge
        .submit_turn("soak-eof", turn_req("second", 1_200))
        .await
        .expect_err("truncated chunked SSE stream must fail");
    assert!(!err2.to_string().is_empty());

    let recovered = bridge
        .submit_turn("soak-eof", turn_req("third", 1_300))
        .await
        .expect("next turn must recover cleanly on same session");
    assert_eq!(recovered.output_text.as_deref(), Some("clean-recovery-1a"));

    verify_ledger_intact(tmp.path(), "soak-eof");
    srv.abort();
}

#[tokio::test]
async fn soak_01b_malformed_json_chunk_fails_and_recovers() {
    let bad_sse = "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: {broken_json\n\n";
    let resp_bad = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        bad_sse.len(),
        bad_sse
    )
    .into_bytes();

    let (endpoint, srv) = spawn_raw_sequence_server(vec![resp_bad]).await;
    let tmp = TempDir::new().expect("tmp");
    let ws = TempDir::new().expect("ws");
    let bridge = open_bridge_with_gateway(tmp.path(), ws.path(), &endpoint, 2_000, None);
    create_sess(&bridge, "soak-json");

    let err = bridge
        .submit_turn("soak-json", turn_req("bad json", 1_100))
        .await
        .expect_err("malformed JSON chunk must fail");
    assert!(
        err.to_string().to_lowercase().contains("decode")
            || err.to_string().to_lowercase().contains("json"),
        "unexpected error for malformed JSON chunk: {err}"
    );

    let ok = bridge
        .submit_turn("soak-json", turn_req("recover", 1_200))
        .await
        .expect("session must recover after malformed JSON chunk");
    assert_eq!(ok.output_text.as_deref(), Some("recovered-ok"));
    verify_ledger_intact(tmp.path(), "soak-json");
    srv.abort();
}

#[tokio::test]
async fn soak_01c_upstream_5xx_and_stream_timeout_recover_cleanly() {
    let r500 = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"error\":\"boom-500-ok\"}".to_vec();
    let r503 = b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"error\":\"boom-503-ok\"}".to_vec();
    let r529 = b"HTTP/1.1 529 Overloaded\r\nContent-Type: application/json\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"error\":\"boom-529-ok\"}".to_vec();

    // 1st turn: 500; 2nd turn: 503 across retries (max_retries=3 => 4 attempts); 3rd turn: 529; 4th turn: recovers.
    let (endpoint, srv) = spawn_raw_sequence_server(vec![
        r500,
        r503.clone(),
        r503.clone(),
        r503.clone(),
        r503,
        r529,
    ])
    .await;
    let tmp = TempDir::new().expect("tmp");
    let ws = TempDir::new().expect("ws");
    let bridge = open_bridge_with_gateway(tmp.path(), ws.path(), &endpoint, 1_500, None);
    create_sess(&bridge, "soak-5xx");

    let err_500 = bridge
        .submit_turn("soak-5xx", turn_req("hit 500", 1_100))
        .await
        .expect_err("500 must error cleanly");
    assert!(err_500.to_string().contains("500"), "got: {err_500}");

    let err_503 = bridge
        .submit_turn("soak-5xx", turn_req("hit 503", 1_150))
        .await
        .expect_err("503 exhaustion must error cleanly");
    assert!(err_503.to_string().contains("503"), "got: {err_503}");

    let err_529 = bridge
        .submit_turn("soak-5xx", turn_req("hit 529", 1_180))
        .await
        .expect_err("529 must error cleanly");
    assert!(err_529.to_string().contains("529"), "got: {err_529}");

    // Recovery after 5xx
    let recovered = bridge
        .submit_turn("soak-5xx", turn_req("after 5xx", 1_200))
        .await
        .expect("must recover after 5xx");
    assert!(recovered.output_text.is_some());
    verify_ledger_intact(tmp.path(), "soak-5xx");
    srv.abort();

    // Dedicated server for 503 exhaustion and 529 and timeout
    let (ep_timeout, srv_t) = spawn_hanging_then_ok_server(4, Duration::from_secs(2)).await;
    let tmp2 = TempDir::new().expect("tmp2");
    let ws2 = TempDir::new().expect("ws2");
    let bridge2 = open_bridge_with_gateway(tmp2.path(), ws2.path(), &ep_timeout, 250, None);
    create_sess(&bridge2, "soak-timeout");

    let start = Instant::now();
    let err_t = bridge2
        .submit_turn("soak-timeout", turn_req("hang", 2_000))
        .await
        .expect_err("hanging upstream must time out");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "timeout took too long: {:?}",
        start.elapsed()
    );
    assert!(!err_t.to_string().is_empty());

    // Reopen bridge against a fresh recovery mock server with SimulatedMockServer provenance.
    drop(bridge2);
    srv_t.abort();
    let (ep_ok, srv_ok) = spawn_hanging_then_ok_server(0, Duration::ZERO).await;
    let bridge2_rec = open_bridge_with_gateway(tmp2.path(), ws2.path(), &ep_ok, 2_000, None);
    let ok2 = bridge2_rec
        .submit_turn("soak-timeout", turn_req("after timeout", 2_100))
        .await
        .expect("must recover after timeout");
    assert_eq!(ok2.output_text.as_deref(), Some("after-cancel-ok"));
    verify_ledger_intact(tmp2.path(), "soak-timeout");
    srv_ok.abort();
}

// ============================================================================
// 2. Ephemeral loopback :4771-style engine unreachable / timeout / truncated close
// ============================================================================

#[tokio::test]
async fn soak_02_engine_refused_timeout_and_truncated_http_degrade_honestly() {
    // 2a: connection refused (bind then drop immediately).
    let refused_url = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        format!("http://127.0.0.1:{port}")
    };

    // 2b: slow response timeout (accepts and sleeps 2s while client timeout is 200ms).
    let slow_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind slow");
    let slow_addr = slow_listener.local_addr().expect("addr");
    let slow_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = slow_listener.accept().await {
            tokio::spawn(async move {
                read_http_request(&mut stream).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    let slow_url = format!("http://{slow_addr}");

    // 2c: mid-response truncated close (Content-Length: 512, writes 10 bytes and closes).
    let trunc_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind trunc");
    let trunc_addr = trunc_listener.local_addr().expect("addr");
    let trunc_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = trunc_listener.accept().await {
            tokio::spawn(async move {
                read_http_request(&mut stream).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 512\r\nConnection: close\r\n\r\n{\"ok\":true")
                    .await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            });
        }
    });
    let trunc_url = format!("http://{trunc_addr}");

    for (label, url) in [
        ("refused", refused_url),
        ("timeout", slow_url),
        ("truncated_close", trunc_url),
    ] {
        let tmp = TempDir::new().expect("tmp");
        let ws = TempDir::new().expect("ws");
        let eng_cfg = AxonEngineConfig {
            base_url: url,
            mcp_token: None,
            timeout_ms: 200,
        };
        let bridge = SessionBridge::open(BridgeConfig {
            data_dir: tmp.path().to_path_buf(),
            workspace_root: Some(ws.path().to_path_buf()),
            gateway: None,
            engine: Some(eng_cfg.clone()),
            budget_limits: BudgetLimits::default(),
        })
        .expect("open bridge");
        let client = AxonEngineClient::new(eng_cfg).expect("engine client");

        let started = Instant::now();
        let summary = bridge.sandbox_health_summary().await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{label}: sandbox_health_summary hung: {:?}",
            started.elapsed()
        );
        assert!(summary.managed_route.endpoint_configured, "{label}");
        assert!(!summary.managed_route.reachable, "{label}");
        assert_eq!(
            summary.managed_route.availability,
            ManagedSandboxAvailability::Unreachable,
            "{label}"
        );
        assert!(summary.managed_route.degraded_reason.is_some(), "{label}");
        assert!(summary.effective_degraded_reason.is_some(), "{label}");
        assert_eq!(
            summary.local_kernel_enforced,
            summary.host_probe.is_kernel_enforced(),
            "{label}: must never fabricate local kernel enforcement"
        );
        #[cfg(windows)]
        assert!(
            !summary.local_kernel_enforced,
            "{label}: Windows local mode must report local_kernel_enforced=false"
        );

        let started = Instant::now();
        assert!(bridge.engine_health().await.is_err(), "{label}");
        let avail = client.probe_or_degrade().await;
        assert!(!avail.online, "{label}");
        assert!(avail.degraded_reason.is_some(), "{label}");
        assert!(client.swarm_projection().await.is_err(), "{label}");
        let slots = bridge.healthy_slots(None, None).await;
        assert!(
            slots.standalone_mode,
            "{label}: healthy_slots must degrade to standalone_mode"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{label}: engine probes hung: {:?}",
            started.elapsed()
        );
    }

    slow_srv.abort();
    trunc_srv.abort();
}

// ============================================================================
// 3. Concurrency, paging, truncated-tail JSONL resilience, cancels, zombies
// ============================================================================

#[tokio::test]
async fn soak_03a_concurrent_sessions_and_record_paging_stay_consistent() {
    let (endpoint, srv) = spawn_hanging_then_ok_server(0, Duration::ZERO).await;
    let tmp = TempDir::new().expect("tmp");
    let ws = TempDir::new().expect("ws");
    let bridge = Arc::new(open_bridge_with_gateway(
        tmp.path(),
        ws.path(),
        &endpoint,
        5_000,
        None,
    ));

    let mut set = JoinSet::new();
    for s_idx in 0..6 {
        let b = Arc::clone(&bridge);
        set.spawn(async move {
            let sid = format!("conc-sess-{s_idx}");
            create_sess(&b, &sid);
            for t in 0..6 {
                let res = b
                    .submit_turn(&sid, turn_req(&format!("msg-{s_idx}-{t}"), 10_000 + t * 10))
                    .await
                    .expect("concurrent turn must succeed");
                assert!(res.output_text.is_some());
                let _ = b
                    .list_records_page(&sid, None, 5)
                    .expect("page during writes");
                let _ = b.list_sessions().expect("list_sessions during writes");
            }
            sid
        });
    }

    let mut sids = Vec::new();
    while let Some(joined) = set.join_next().await {
        sids.push(joined.expect("join"));
    }
    assert_eq!(sids.len(), 6);

    for sid in sids {
        let ledger = verify_ledger_intact(tmp.path(), &sid);
        let expected_seqs: Vec<u64> = ledger.records().iter().map(|r| r.seq).collect();
        assert!(expected_seqs.len() > 10, "expected >10 records for {sid}");

        // Page backwards and verify exact, gapless, duplicate-free reconstruction.
        let mut collected = Vec::new();
        let mut seen = BTreeSet::new();
        let mut before_seq = None;
        loop {
            let page = bridge
                .list_records_page(&sid, before_seq, 4)
                .expect("paged read");
            assert_eq!(page.total_records, expected_seqs.len());
            for rec in &page.records {
                assert!(seen.insert(rec.seq), "duplicate seq {} in {sid}", rec.seq);
            }
            collected.extend(page.records.iter().map(|r| r.seq));
            if !page.has_more {
                break;
            }
            before_seq = page.oldest_seq;
        }
        collected.sort_unstable();
        assert_eq!(collected, expected_seqs, "paging mismatch for {sid}");
    }
    srv.abort();
}

#[tokio::test]
async fn soak_03b_truncated_tail_ledger_does_not_crash_list_sessions_or_resume() {
    let tmp = TempDir::new().expect("tmp");
    let ws = TempDir::new().expect("ws");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open");
    create_sess(&bridge, "healthy-sess");
    create_sess(&bridge, "crashed-tail-sess");
    drop(bridge);

    // Append an incomplete trailing JSON line (simulating process crash mid-write).
    let bad_path = tmp.path().join("sessions").join("crashed-tail-sess.jsonl");
    let mut raw = fs::read(&bad_path).expect("read");
    raw.extend_from_slice(b"{\"seq\":99,\"partial\":true");
    fs::write(&bad_path, raw).expect("write truncated tail");

    // Reopen bridge fresh from disk.
    let reopened = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("reopen");

    let sessions = reopened
        .list_sessions()
        .expect("list_sessions must survive one truncated-tail jsonl");
    let ids: BTreeSet<String> = sessions.into_iter().map(|s| s.session_id).collect();
    assert!(ids.contains("healthy-sess"));
    assert!(ids.contains("crashed-tail-sess"));

    let resumed = reopened
        .resume_session("crashed-tail-sess")
        .expect("resume_session must recover truncated tail safely");
    assert_eq!(resumed.summary.session_id, "crashed-tail-sess");
    verify_ledger_intact(tmp.path(), "crashed-tail-sess");
}

#[tokio::test]
async fn soak_03c_repeated_cancels_recover_without_deadlock() {
    let (endpoint, srv) = spawn_hanging_then_ok_server(5, Duration::from_secs(5)).await;
    let tmp = TempDir::new().expect("tmp");
    let ws = TempDir::new().expect("ws");
    let bridge = Arc::new(open_bridge_with_gateway(
        tmp.path(),
        ws.path(),
        &endpoint,
        5_000,
        None,
    ));
    create_sess(&bridge, "soak-cancel");

    for round in 0..5u64 {
        let b_turn = Arc::clone(&bridge);
        let handle = tokio::spawn(async move {
            b_turn
                .submit_turn(
                    "soak-cancel",
                    turn_req(&format!("hang-{round}"), 3_000 + round),
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        let cancelled = bridge.cancel_turn("soak-cancel").expect("cancel_turn");
        assert!(
            cancelled,
            "round {round}: cancel_turn should find active turn"
        );
        let res = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("cancel must unblock within 3s")
            .expect("join");
        assert!(
            res.is_err(),
            "round {round}: cancelled turn must return Err"
        );
    }

    let ok = bridge
        .submit_turn("soak-cancel", turn_req("final-ok", 4_000))
        .await
        .expect("turn after 5 cancels must succeed");
    assert_eq!(ok.output_text.as_deref(), Some("after-cancel-ok"));
    verify_ledger_intact(tmp.path(), "soak-cancel");
    srv.abort();
}

#[test]
fn soak_03d_bg_process_stop_and_drop_leave_no_zombie_children() {
    let ws = TempDir::new().expect("ws");
    let pid_file = ws.path().join("child.pid");
    let mgr = BackgroundProcessManager::new();

    let cmd = if cfg!(unix) {
        "sleep 30 & echo $! > child.pid; wait".to_string()
    } else {
        format!(
            "python -c \"import os,time; open(r'{}','w').write(str(os.getpid())); time.sleep(30)\"",
            pid_file.display()
        )
    };
    let info = mgr
        .start(
            "soak-proc",
            ws.path(),
            &cmd,
            SandboxProfile::WorkspaceStandard,
        )
        .expect("start bg process");

    let deadline = Instant::now() + Duration::from_secs(10);
    let child_pid: u32 = loop {
        if let Ok(txt) = fs::read_to_string(&pid_file)
            && let Ok(p) = txt.trim().parse::<u32>()
        {
            break p;
        }
        if Instant::now() >= deadline {
            let st = mgr.status(&info.proc_id, 50).ok();
            panic!(
                "child did not write PID file in time (stdout={:?}, stderr={:?})",
                st.as_ref().map(|s| s.stdout_tail.as_str()),
                st.as_ref().map(|s| s.stderr_tail.as_str())
            );
        }
        std::thread::sleep(Duration::from_millis(30));
    };

    mgr.stop(&info.proc_id).expect("stop bg process");
    let reap_deadline = Instant::now() + Duration::from_secs(5);
    while is_pid_alive(child_pid) && Instant::now() < reap_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !is_pid_alive(child_pid),
        "grandchild/child PID {child_pid} still alive after BackgroundProcessManager::stop"
    );

    // Also verify Drop cleans up a second spawned child.
    let pid_file_2 = ws.path().join("child2.pid");
    let child_pid_2 = {
        let mgr2 = BackgroundProcessManager::new();
        let cmd2 = if cfg!(unix) {
            "sleep 30 & echo $! > child2.pid; wait".to_string()
        } else {
            format!(
                "python -c \"import os,time; open(r'{}','w').write(str(os.getpid())); time.sleep(30)\"",
                pid_file_2.display()
            )
        };
        let info2 = mgr2
            .start(
                "soak-proc-2",
                ws.path(),
                &cmd2,
                SandboxProfile::WorkspaceStandard,
            )
            .expect("start bg process 2");
        let dl = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(txt) = fs::read_to_string(&pid_file_2)
                && let Ok(p) = txt.trim().parse::<u32>()
            {
                break p;
            }
            if Instant::now() >= dl {
                let st = mgr2.status(&info2.proc_id, 50).ok();
                panic!(
                    "child2 did not write PID file (stdout={:?}, stderr={:?})",
                    st.as_ref().map(|s| s.stdout_tail.as_str()),
                    st.as_ref().map(|s| s.stderr_tail.as_str())
                );
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }; // Drop mgr2 here

    let reap_dl2 = Instant::now() + Duration::from_secs(5);
    while is_pid_alive(child_pid_2) && Instant::now() < reap_dl2 {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !is_pid_alive(child_pid_2),
        "child2 PID {child_pid_2} still alive after BackgroundProcessManager drop"
    );
}

// ============================================================================
// 4. Non-UTF-8 files, ultra-long multibyte lines, ring buffer UTF-8, large offload
// ============================================================================

fn call_tool(
    ops: &LocalWorkspaceOps,
    name: &str,
    args: serde_json::Value,
) -> soma_core::ToolExecutionOutput {
    let req = ToolCallRequest {
        call_id: format!("soak-{name}"),
        tool_name: name.to_string(),
        arguments: args,
        access_mode: ops.lookup_access_mode(name).expect("access mode"),
        timeout_ms: None,
    };
    ops.execute_single_approved(&req, inline_budget_for_tool(name))
        .expect("execute_single_approved must not error")
}

#[test]
fn soak_04a_non_utf8_and_binary_files_never_panic_or_corrupt_neighbors() {
    let ws = TempDir::new().expect("ws");
    let valid_path = ws.path().join("valid.txt");
    let mixed_path = ws.path().join("mixed.txt");
    let bin_path = ws.path().join("raw.bin");
    fs::write(&valid_path, "alpha\nbeta\ngamma\n").expect("write valid");
    fs::write(
        &mixed_path,
        b"line1 valid\n\xff\xfe\xfd\x80 binary\nline3 valid\n",
    )
    .expect("write mixed");
    fs::write(&bin_path, [0x00u8, 0x01, 0xff, 0xfe, 0x80, 0x99, 0x00]).expect("write bin");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    let single = call_tool(&ops, "read_file", json!({ "path": "mixed.txt" }));
    assert!(
        !single.ok,
        "non-UTF-8 single read should report clean error"
    );

    let batch = call_tool(
        &ops,
        "read_file",
        json!({ "paths": ["valid.txt", "mixed.txt", "raw.bin"] }),
    );
    assert!(
        batch.ok,
        "batch read with valid neighbor should succeed gracefully"
    );
    assert!(batch.output_preview.contains("alpha"));
    assert!(batch.output_preview.contains("[error:"));

    let search = call_tool(&ops, "search_text", json!({ "query": "alpha" }));
    assert!(search.ok, "search_text failed: {:?}", search.error);
    assert!(search.output_preview.contains("valid.txt"));

    let edit = call_tool(
        &ops,
        "edit_file",
        json!({ "path": "mixed.txt", "old_text": "line1", "new_text": "changed" }),
    );
    assert!(!edit.ok, "edit_file must reject non-UTF-8 cleanly");
    assert_eq!(
        fs::read_to_string(&valid_path).expect("valid intact"),
        "alpha\nbeta\ngamma\n"
    );

    let rm = call_tool(&ops, "remove_file", json!({ "path": "raw.bin" }));
    assert!(rm.ok, "remove_file must handle binary file cleanly");
    assert!(!bin_path.exists());
    assert!(valid_path.exists());
}

#[test]
fn soak_04b_ultra_long_multibyte_line_respects_budget_and_utf8_boundaries() {
    let ws = TempDir::new().expect("ws");
    // 55_000 * 3 bytes ("中") = 165_000 bytes on a single line (>128 KiB).
    let long_line = "中".repeat(55_000);
    fs::write(ws.path().join("long.txt"), &long_line).expect("write long");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let out = call_tool(&ops, "read_file", json!({ "path": "long.txt" }));
    assert!(
        out.ok,
        "large command failed: err={:?} preview={}",
        out.error, out.output_preview
    );
    assert!(
        out.output_preview.len() <= READ_FILE_INLINE_BUDGET + 256,
        "output_preview exceeded budget: {}",
        out.output_preview.len()
    );
    assert!(!out.output_preview.contains('\u{FFFD}'));

    let line_trunc = truncate_on_line_boundary(&long_line, 4_096, "hdl_long");
    assert!(line_trunc.len() <= 4_096);
    assert!(!line_trunc.contains('\u{FFFD}'));

    let ht_trunc = truncate_head_tail(&long_line, 4_096, "hdl_ht");
    assert!(ht_trunc.len() <= 4_096);
    assert!(!ht_trunc.contains('\u{FFFD}'));
}

#[test]
fn soak_04c_bg_ring_buffer_multibyte_utf8_truncation_has_no_replacement_chars() {
    let ws = TempDir::new().expect("ws");
    let mgr = BackgroundProcessManager::new();
    // Write ~270 KiB of 3-byte UTF-8 chars across chunk boundaries so both front trim
    // and trailing slice boundaries are stressed inside the 128 KiB ring buffer.
    let cmd = "python -c \"import sys; b=('中'*90000).encode('utf-8'); sys.stdout.buffer.write(b); sys.stdout.buffer.flush()\"";
    let info = mgr
        .start_with_limits(
            "soak-ring",
            ws.path(),
            cmd,
            SandboxProfile::WorkspaceStandard,
            ProcessExecutionLimits {
                timeout_ms: Some(15_000),
                max_log_buffer_bytes: MAX_BG_LOG_BUFFER_BYTES,
                max_total_output_bytes: None,
            },
        )
        .expect("start");

    let deadline = Instant::now() + Duration::from_secs(15);
    let final_status = loop {
        let st = mgr.status(&info.proc_id, 50).expect("status");
        if !st.info.running {
            break st;
        }
        assert!(Instant::now() < deadline, "ring buffer command timed out");
        std::thread::sleep(Duration::from_millis(30));
    };
    let metrics = mgr.metrics(&info.proc_id).expect("metrics");
    assert!(
        metrics.stdout_truncated,
        "expected stdout ring buffer truncation"
    );
    assert!(
        metrics.stdout_retained_bytes <= MAX_BG_LOG_BUFFER_BYTES,
        "retained bytes exceeded 128 KiB: {}",
        metrics.stdout_retained_bytes
    );
    assert!(
        !final_status.stdout_tail.contains('\u{FFFD}'),
        "ring buffer produced corrupted UTF-8 replacement char(s)"
    );
}

#[test]
fn soak_04d_large_command_output_offloads_within_inline_budget() {
    let ws = TempDir::new().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    ops.configure_sandbox(
        SandboxProfile::WorkspaceStandard,
        false,
        soma_core::sandbox::ManagedSandboxConfig {
            daemon_endpoint: None,
            helper_path: None,
            disable_implicit_helper_discovery: true,
            ..Default::default()
        },
    );
    // Emit ~300 KiB of ASCII lines.
    let cmd = "python -c \"print(('A'*99 + '\\n') * 3000, end='')\"";
    let out = call_tool(&ops, "run_command", json!({ "command": cmd }));
    assert!(
        out.ok,
        "large command failed: err={:?} preview={}",
        out.error, out.output_preview
    );
    assert!(
        out.offloaded_handle.is_some(),
        "expected >256 KiB output to offload"
    );
    assert!(
        out.output_preview.len() <= COMMAND_SEARCH_INLINE_BUDGET + 512,
        "output_preview exceeded command budget: {}",
        out.output_preview.len()
    );
}
