#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use soma_core::stream_replay::{
    SessionEventReplay, format_resync_sse_frame, format_sse_frame, parse_last_event_id,
};
use soma_core::{
    BridgeConfig, BridgeEvent, BridgeServerConfig, SessionBridge, start_bridge_server,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn make_event(session_id: &str, text: &str) -> BridgeEvent {
    BridgeEvent::TurnDelta {
        session_id: session_id.to_string(),
        turn_index: 1,
        delta: text.to_string(),
    }
}

#[test]
fn replay_ring_eviction_and_cursor_helpers() {
    let replay = SessionEventReplay::with_limits(3, 1024 * 1024);
    let id1 = replay.record(make_event("s1", "a"));
    let id2 = replay.record(make_event("s1", "b"));
    let id3 = replay.record(make_event("s1", "c"));
    let id4 = replay.record(make_event("s1", "d"));
    let id5 = replay.record(make_event("s1", "e"));
    assert_eq!((id1, id2, id3, id4, id5), (1, 2, 3, 4, 5));

    // Ring retains [id3, id4, id5]: resuming after id2 loses nothing.
    let ok = replay.replay_since("s1", id2);
    assert!(!ok.truncated);
    assert_eq!(ok.events.len(), 3);
    assert_eq!(ok.events[0].0, id3);
    assert_eq!(ok.events[2].0, id5);

    // Resuming after id1 IS truncated because id2 was evicted.
    let trunc = replay.replay_since("s1", id1);
    assert!(trunc.truncated);
    assert_eq!(trunc.oldest_event_id, Some(id3));

    // Other session must NOT inherit s1's eviction truncation.
    let s2_id = replay.record(make_event("s2", "x"));
    assert!(!replay.replay_since("s2", s2_id - 1).truncated);

    assert_eq!(
        parse_last_event_id(Some(" 42 "), "last_event_id=7"),
        Some(42)
    );
    assert_eq!(
        parse_last_event_id(None, "foo=bar&last_event_id=19"),
        Some(19)
    );
    assert_eq!(parse_last_event_id(Some(""), ""), None);

    let frame = format_sse_frame(id5, &make_event("s1", "e")).expect("format");
    assert!(frame.starts_with(&format!("id: {id5}\nevent: bridge\ndata: ")));
    let resync = format_resync_sse_frame("s1", Some(id3), Some(id5));
    assert!(resync.contains("stream_resync_required"));
}

async fn read_sse_events(
    addr: std::net::SocketAddr,
    path: &str,
    last_event_id: Option<u64>,
    want: usize,
) -> Vec<(Option<u64>, String)> {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let hdr = last_event_id
        .map(|id| format!("Last-Event-ID: {id}\r\n"))
        .unwrap_or_default();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{hdr}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.expect("send req");

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.expect("read header");
        assert!(n > 0, "unexpected EOF in headers");
        if line == "\r\n" || line == "\n" {
            break;
        }
    }

    let mut out = Vec::new();
    let mut cur_id = None;
    let mut cur_data = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while out.len() < want && Instant::now() < deadline {
        line.clear();
        let read_res =
            tokio::time::timeout(Duration::from_millis(500), reader.read_line(&mut line)).await;
        match read_res {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(_)) => {
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                if let Some(rest) = trimmed.strip_prefix("id:") {
                    cur_id = rest.trim().parse::<u64>().ok();
                } else if let Some(rest) = trimmed.strip_prefix("data:") {
                    cur_data = Some(rest.trim().to_string());
                } else if trimmed.is_empty()
                    && let Some(data) = cur_data.take()
                {
                    out.push((cur_id.take(), data));
                }
            }
            Ok(Err(_)) => break,
        }
    }
    out
}

#[tokio::test]
async fn sse_reconnect_with_header_query_resync_and_multi_subscriber() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bridge: Arc<SessionBridge> = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: Default::default(),
    })
    .expect("open bridge")
    .into_shared();
    bridge.event_replay().set_limits(4, 1024 * 1024);

    let handle = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");
    let addr = handle.addr();

    let id1 = bridge.event_replay().record(make_event("s1", "chunk-1"));
    let id2 = bridge.event_replay().record(make_event("s1", "chunk-2"));
    let id3 = bridge.event_replay().record(make_event("s1", "chunk-3"));

    // Header resume after id1 -> receives id2 and id3 with zero duplicates.
    let via_hdr = read_sse_events(addr, "/v1/sessions/s1/events", Some(id1), 2).await;
    assert_eq!(via_hdr.len(), 2);
    assert_eq!(via_hdr[0].0, Some(id2));
    assert_eq!(via_hdr[1].0, Some(id3));

    // Query resume after id2 -> receives id3 only.
    let via_q = read_sse_events(
        addr,
        &format!("/v1/sessions/s1/events?last_event_id={id2}"),
        None,
        1,
    )
    .await;
    assert_eq!(via_q.len(), 1);
    assert_eq!(via_q[0].0, Some(id3));

    // Evict past id1 (ring cap = 4 -> push 3 more so id2 is evicted too).
    let _id4 = bridge.event_replay().record(make_event("s1", "chunk-4"));
    let _id5 = bridge.event_replay().record(make_event("s1", "chunk-5"));
    let _id6 = bridge.event_replay().record(make_event("s1", "chunk-6"));
    let resync = read_sse_events(addr, "/v1/sessions/s1/events", Some(id1), 2).await;
    assert!(
        resync
            .iter()
            .any(|(_, d)| d.contains("stream_resync_required")),
        "expected stream_resync_required, got: {resync:?}"
    );

    // Concurrent multi-subscriber check (ring holds id3..=id6, resume after id3 -> 3 events).
    let c1 =
        tokio::spawn(
            async move { read_sse_events(addr, "/v1/sessions/s1/events", Some(id3), 3).await },
        );
    let c2 =
        tokio::spawn(
            async move { read_sse_events(addr, "/v1/sessions/s1/events", Some(id3), 3).await },
        );
    let (r1, r2) = tokio::join!(c1, c2);
    let r1 = r1.expect("c1");
    let r2 = r2.expect("c2");
    assert_eq!(r1, r2);
    assert_eq!(r1.len(), 3);

    handle.shutdown();
}
