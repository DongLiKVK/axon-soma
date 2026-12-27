#![forbid(unsafe_code)]

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use std::{fs, path::Path};

use axon_budget::BudgetLimits;
use axon_ops_adapter::PermissionMode;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::config::ToolLoadingMode;
use soma_core::{
    BridgeConfig, BridgeEvent, CreateSessionRequest, SessionBridge, SubmitTurnRequest,
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

type CapturedList = Arc<Mutex<Vec<(Value, usize)>>>;

enum MockStep {
    Chunked(String, bool, u64),
    Http400(&'static str),
}

const MSG_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock-anthropic\",\"content\":[],\"usage\":{\"input_tokens\":120,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}\n\n";
const MSG_END: &str = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":24}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

fn sse_delta(delta: Value) -> String {
    format!(
        "event: content_block_delta\ndata: {}\n\n",
        json!({"type": "content_block_delta", "index": 0, "delta": delta})
    )
}
fn sse_tool_start(id: &str, name: &str) -> String {
    format!(
        "{MSG_START}event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"{name}\",\"input\":{{}}}}}}\n\n"
    )
}
fn sse_tool(id: &str, name: &str, input: &Value, step: usize) -> String {
    let raw = serde_json::to_string(input).expect("json");
    let (mut out, bytes, mut pos) = (sse_tool_start(id, name), raw.as_bytes(), 0usize);
    while pos < bytes.len() {
        let mut end = (pos + step.max(1)).min(bytes.len());
        while end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
            end += 1;
        }
        let s = std::str::from_utf8(&bytes[pos..end]).expect("utf8");
        out.push_str(&sse_delta(
            json!({"type": "input_json_delta", "partial_json": s}),
        ));
        pos = end;
    }
    out + MSG_END
}
fn sse_text_stop(text: &str) -> String {
    format!(
        "{MSG_START}event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n{}{}",
        sse_delta(json!({"type": "text_delta", "text": text})),
        MSG_END.replace("tool_use", "end_turn")
    )
}

async fn read_http_body(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let (mut buf, mut tmp) = (Vec::with_capacity(4096), [0u8; 4096]);
    let hdr_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let clen = String::from_utf8_lossy(&buf[..hdr_end])
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < hdr_end + clen {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some(buf[hdr_end..hdr_end.saturating_add(clen)].to_vec())
}

async fn spawn_mock(steps: Vec<MockStep>) -> (String, CapturedList, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cap: CapturedList = Arc::new(Mutex::new(Vec::new()));
    let (cap_s, steps, idx) = (
        Arc::clone(&cap),
        Arc::new(steps),
        Arc::new(AtomicUsize::new(0)),
    );
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (c, st, ix) = (Arc::clone(&cap_s), Arc::clone(&steps), Arc::clone(&idx));
            tokio::spawn(async move {
                let Some(body) = read_http_body(&mut stream).await else {
                    return;
                };
                c.lock().push((
                    serde_json::from_slice(&body).unwrap_or(Value::Null),
                    body.len(),
                ));
                let chunked = |sse: &str, eof: bool| {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{sse}\r\n{}",
                        sse.len(),
                        if eof { "0\r\n\r\n" } else { "" }
                    )
                };
                match st.get(ix.fetch_add(1, Ordering::SeqCst)) {
                    Some(MockStep::Http400(b)) => {
                        let _ = stream.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len()).as_bytes()).await;
                    }
                    Some(MockStep::Chunked(sse, eof, ms)) => {
                        let _ = stream.write_all(chunked(sse, *eof).as_bytes()).await;
                        let _ = stream.flush().await;
                        if *ms > 0 {
                            tokio::time::sleep(Duration::from_millis(*ms)).await;
                        }
                    }
                    None => {
                        let _ = stream
                            .write_all(chunked(&sse_text_stop("fallback"), true).as_bytes())
                            .await;
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), cap, task)
}

fn setup_bridge(
    data: &Path,
    ws: &Path,
    url: &str,
    model: &str,
    timeout_ms: u64,
    sid: &str,
) -> SessionBridge {
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data.to_path_buf(),
        workspace_root: Some(ws.to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge");
    let gw_req = json!({
        "provider_id": "mock-anthropic", "endpoint_url": url, "default_model": model,
        "api_format": "anthropic_messages", "api_key": "offline-test-key",
        "timeout_ms": timeout_ms, "expected_provenance": "simulated_mock_server"
    });
    bridge
        .configure_gateway(serde_json::from_value(gw_req).expect("gw req"))
        .expect("configure gateway");
    bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    let sess = CreateSessionRequest {
        session_id: sid.into(),
        model_id: model.into(),
        provider_id: "mock-anthropic".into(),
        timestamp_ms: 1_000,
    };
    bridge.create_session(sess).expect("create session");
    bridge
        .set_permission_mode(sid, PermissionMode::AutoEdit)
        .expect("auto_edit");
    bridge
}

fn allow_tools(ws: &Path, tools: &[&str]) {
    let dir = ws.join(".soma");
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(
        dir.join("permissions.json"),
        json!({ "allow_tools": tools }).to_string(),
    )
    .expect("perms");
}

fn turn_req(content: &str, max_rounds: usize) -> SubmitTurnRequest {
    SubmitTurnRequest {
        content: content.into(),
        attachment_ids: Vec::new(),
        requested_tool_names: Vec::new(),
        memory_query: None,
        dry_run: false,
        stream: true,
        max_tool_rounds: Some(max_rounds),
        timestamp_ms: 2_000,
    }
}

struct EventCollector {
    plans: Arc<Mutex<Vec<(String, bool, usize)>>>,
    deltas: Arc<Mutex<String>>,
    task: JoinHandle<()>,
}

fn collect_events(bridge: &SessionBridge) -> EventCollector {
    let mut rx = bridge.subscribe();
    let (plans, deltas) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(String::new())),
    );
    let (p, d) = (Arc::clone(&plans), Arc::clone(&deltas));
    let task = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            match ev {
                BridgeEvent::PromptPlanned {
                    prefix_sha256,
                    compacted,
                    folded_segments,
                    ..
                } => p.lock().push((prefix_sha256, compacted, folded_segments)),
                BridgeEvent::TurnDelta { delta, .. } => d.lock().push_str(&delta),
                _ => {}
            }
        }
    });
    EventCollector {
        plans,
        deltas,
        task,
    }
}

#[tokio::test]
async fn w13_01_bridge_dynamic_max_tokens_400_clamp_and_tool_use_sse_recovery() {
    let (ws, data) = (tempdir().expect("ws"), tempdir().expect("data"));
    fs::write(ws.path().join("a.txt"), "alpha\n").expect("a");
    fs::write(ws.path().join("b.txt"), "beta\n").expect("b");
    let partial = format!(
        "{}{}",
        sse_tool_start("t1", "read_file"),
        sse_delta(json!({"type": "input_json_delta", "partial_json": "{\"path\":\"a"}))
    );
    let (url, cap, srv) = spawn_mock(vec![
        MockStep::Chunked(partial, false, 600),
        MockStep::Chunked(sse_tool("t1", "read_file", &json!({"path": "a.txt"}), 8), true, 0),
        MockStep::Http400(r#"{"error":{"type":"invalid_request_error","message":"valid range of max_tokens is [1, 4096]"}}"#),
        MockStep::Chunked(sse_tool("t2", "read_file", &json!({"path": "b.txt"}), 12), false, 4_000),
        MockStep::Chunked(sse_text_stop("recovered-ok"), true, 0),
    ])
    .await;

    let bridge = setup_bridge(data.path(), ws.path(), &url, "deepseek-chat", 150, "w13-01");
    let col = collect_events(&bridge);
    let t0 = Instant::now();
    let out = bridge
        .submit_turn("w13-01", turn_req("read a and b", 6))
        .await
        .expect("w13-01 ok");
    let elapsed = t0.elapsed();
    tokio::time::sleep(Duration::from_millis(30)).await;
    col.task.abort();
    srv.abort();

    assert!(elapsed < Duration::from_secs(3), "hung on EOF: {elapsed:?}");
    assert_eq!(out.output_text.as_deref(), Some("recovered-ok"));
    assert_eq!(*col.deltas.lock(), "recovered-ok");
    let caps: Vec<_> = cap
        .lock()
        .iter()
        .map(|(v, _)| v["max_tokens"].as_u64())
        .collect();
    assert_eq!(caps, [8192, 8192, 8192, 4096, 4096].map(Some));
}

#[tokio::test]
async fn w13_02_bridge_large_output_past_4096_succeeds_without_truncation() {
    let (ws, data) = (tempdir().expect("ws"), tempdir().expect("data"));
    allow_tools(ws.path(), &["write_file"]);
    let large: String = (0..400)
        .map(|i| format!("record_{i:04}: payload_segment_alpha_beta_gamma_delta\n"))
        .collect();
    assert!(large.len() > 18_000);
    let (url, cap, srv) = spawn_mock(vec![
        MockStep::Chunked(
            sse_tool(
                "w_big",
                "write_file",
                &json!({"path": "large_out.txt", "content": large}),
                1_024,
            ),
            true,
            0,
        ),
        MockStep::Chunked(sse_text_stop("large-write-ok"), true, 0),
    ])
    .await;
    let bridge = setup_bridge(
        data.path(),
        ws.path(),
        &url,
        "deepseek-reasoner",
        5_000,
        "w13-02",
    );
    let out = bridge
        .submit_turn("w13-02", turn_req("write large file", 4))
        .await
        .expect("w13-02 ok");
    srv.abort();
    assert_eq!(out.output_text.as_deref(), Some("large-write-ok"));
    assert_eq!(cap.lock()[0].0["max_tokens"].as_u64(), Some(65_536));
    assert_eq!(
        fs::read_to_string(ws.path().join("large_out.txt")).expect("read"),
        large
    );
}

#[tokio::test]
async fn w13_03_thirty_round_kv_prefix_lock_and_zero_premature_compaction() {
    let (ws, data) = (tempdir().expect("ws"), tempdir().expect("data"));
    let lines: String = (0..30).map(|i| format!("line-{i:02}\n")).collect();
    fs::write(ws.path().join("src.txt"), lines).expect("src");
    allow_tools(ws.path(), &["read_file", "edit_file", "run_command"]);

    let mut steps = Vec::with_capacity(31);
    for r in 0..30usize {
        let (name, args) = match r % 3 {
            0 => ("read_file", json!({"path": "src.txt"})),
            1 => (
                "edit_file",
                json!({"path": "src.txt", "old_str": format!("line-{r:02}"), "new_str": format!("done-{r:02}")}),
            ),
            _ => (
                "run_command",
                json!({"command": format!("echo round_{r:02}")}),
            ),
        };
        steps.push(MockStep::Chunked(
            sse_tool(&format!("c_{r:02}"), name, &args, 64),
            true,
            0,
        ));
    }
    steps.push(MockStep::Chunked(sse_text_stop("kv-locked-30"), true, 0));

    let (url, cap, srv) = spawn_mock(steps).await;
    let bridge = setup_bridge(
        data.path(),
        ws.path(),
        &url,
        "deepseek-chat",
        5_000,
        "w13-03",
    );
    let col = collect_events(&bridge);
    let out = bridge
        .submit_turn("w13-03", turn_req("run 30 tool rounds", 35))
        .await
        .expect("w13-03 ok");
    tokio::time::sleep(Duration::from_millis(50)).await;
    col.task.abort();
    srv.abort();

    assert_eq!(out.output_text.as_deref(), Some("kv-locked-30"));
    assert!(!out.compacted);
    let ps = col.plans.lock();
    assert!(ps.len() >= 30, "expected >=30 plans, got {}", ps.len());
    let sha0 = &ps[0].0;
    for (i, (sha, compacted, folded)) in ps.iter().enumerate() {
        assert!(!compacted && *folded == 0, "round {i} compacted");
        assert_eq!(sha, sha0, "round {i} prefix drifted");
    }
    let reqs = cap.lock();
    assert_eq!(reqs.len(), 31);
    for i in 1..reqs.len() {
        assert!(
            reqs[i].1 >= reqs[i - 1].1,
            "req shrank at {i}: {} -> {}",
            reqs[i - 1].1,
            reqs[i].1
        );
    }
}
