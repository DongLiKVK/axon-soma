use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{CommandOutput, ResourceProfileMode};
use soma_tui::{
    AppState, FeedKind, PoolV022Command, PoolV022Config, execute_pool_v022_command_with,
    parse_pool_v022_command,
};
use tokio::net::TcpListener;

struct MockPoolServer {
    addr: SocketAddr,
    profile: Arc<Mutex<String>>,
    post_calls: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl MockPoolServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let profile = Arc::new(Mutex::new("balanced".to_string()));
        let post_calls = Arc::new(AtomicUsize::new(0));
        let p_srv = Arc::clone(&profile);
        let c_srv = Arc::clone(&post_calls);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let p = Arc::clone(&p_srv);
                let c = Arc::clone(&c_srv);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let p = Arc::clone(&p);
                        let c = Arc::clone(&c);
                        async move {
                            let method = req.method().clone();
                            let path = req.uri().path().to_string();
                            let raw = req.into_body().collect().await.expect("body").to_bytes();
                            let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                            let (status, payload) = match (method, path.as_str()) {
                                (Method::GET, "/api/usage/summary") => (
                                    StatusCode::OK,
                                    json!({
                                        "ok": true,
                                        "global": {
                                            "calls": 8,
                                            "completed": 7,
                                            "failed": 1,
                                            "running": 0,
                                            "cancelled": 0,
                                            "successRate": 0.875,
                                            "promptTokens": 800,
                                            "uncachedPromptTokens": 200,
                                            "cachedPromptTokens": 600,
                                            "completionTokens": 200,
                                            "totalTokens": 1000,
                                            "tokenKnownCalls": 8,
                                            "cacheKnownCalls": 8,
                                            "cacheHitRate": 0.75,
                                            "cacheHitRatePct": 75.0,
                                            "costKnownCalls": 0,
                                            "costUnknownCalls": 8,
                                            "knownCostByUnit": {},
                                            "avgLatencyMs": 120,
                                            "p50LatencyMs": 100,
                                            "p95LatencyMs": 280
                                        },
                                        "bySlot": {},
                                        "byModel": {
                                            "demo-model": {
                                                "calls": 8,
                                                "completed": 7,
                                                "failed": 1,
                                                "running": 0,
                                                "cancelled": 0,
                                                "successRate": 0.875,
                                                "promptTokens": 800,
                                                "uncachedPromptTokens": 200,
                                                "cachedPromptTokens": 600,
                                                "completionTokens": 200,
                                                "totalTokens": 1000,
                                                "tokenKnownCalls": 8,
                                                "cacheKnownCalls": 8,
                                                "cacheHitRate": 0.75,
                                                "cacheHitRatePct": 75.0,
                                                "costKnownCalls": 0,
                                                "costUnknownCalls": 8,
                                                "knownCostByUnit": {},
                                                "avgLatencyMs": 120,
                                                "p50LatencyMs": 100,
                                                "p95LatencyMs": 280
                                            }
                                        }
                                    }),
                                ),
                                (Method::GET, "/api/resource-profile") => {
                                    let cur = p.lock().expect("lock").clone();
                                    (StatusCode::OK, snapshot_json(&cur, None))
                                }
                                (Method::POST, "/api/resource-profile") => {
                                    c.fetch_add(1, Ordering::SeqCst);
                                    let next =
                                        body["profile"].as_str().unwrap_or("balanced").to_string();
                                    let mut guard = p.lock().expect("lock");
                                    let prev = guard.clone();
                                    *guard = next.clone();
                                    (StatusCode::OK, snapshot_json(&next, Some(&prev)))
                                }
                                _ => (StatusCode::NOT_FOUND, json!({ "ok": false })),
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(
                                        serde_json::to_vec(&payload).expect("json"),
                                    )))
                                    .expect("resp"),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        Self {
            addr,
            profile,
            post_calls,
            task,
        }
    }

    fn cfg(&self) -> PoolV022Config {
        PoolV022Config {
            engine_url: format!("http://{}", self.addr),
            timeout_ms: 2_000,
            ..Default::default()
        }
    }
}

impl Drop for MockPoolServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn snapshot_json(cur: &str, prev: Option<&str>) -> Value {
    let (g, w, c) = match cur {
        "light" => (2, 1, 1),
        "full" => (12, 6, 4),
        _ => (6, 2, 2),
    };
    json!({
        "ok": true,
        "profile": cur,
        "previousProfile": prev,
        "allowedProfiles": ["light", "balanced", "full"],
        "configuredSlots": { "global": 12, "writer": 6, "cli": 4 },
        "runnableConcurrency": { "global": g, "writer": w, "cli": c },
        "admission": {
            "readonly": true,
            "heavyWriter": cur != "light",
            "controlPlaneReserved": true,
            "ownedFilesExclusive": true,
            "costTierObservationalOnly": true
        }
    })
}

fn unused_runner(
    _: &std::path::Path,
    _: &[String],
    _: std::time::Duration,
) -> Result<CommandOutput, soma_core::SomaError> {
    panic!("emergency-stop runner must not be invoked");
}

#[test]
fn parses_v022_slash_commands() {
    assert_eq!(
        parse_pool_v022_command("/usage"),
        Some(PoolV022Command::Usage { slot_id: None })
    );
    assert_eq!(
        parse_pool_v022_command("/usage slot-a"),
        Some(PoolV022Command::Usage {
            slot_id: Some("slot-a".into())
        })
    );
    assert_eq!(
        parse_pool_v022_command("/profile"),
        Some(PoolV022Command::ProfileGet)
    );
    assert_eq!(
        parse_pool_v022_command("/profile full"),
        Some(PoolV022Command::ProfileSet(ResourceProfileMode::Full))
    );
    assert_eq!(
        parse_pool_v022_command("/profile ultra"),
        Some(PoolV022Command::ProfileInvalid("ultra".into()))
    );
    assert_eq!(
        parse_pool_v022_command("/estop"),
        Some(PoolV022Command::EstopNeedsConfirm { run_id: None })
    );
    assert_eq!(
        parse_pool_v022_command("/estop --confirm"),
        Some(PoolV022Command::EstopConfirmed { run_id: None })
    );
    assert_eq!(
        parse_pool_v022_command("/estop --run-id job-7 --confirm"),
        Some(PoolV022Command::EstopConfirmed {
            run_id: Some("job-7".into())
        })
    );
    assert_eq!(parse_pool_v022_command("/help"), None);
}

#[tokio::test]
async fn usage_and_profile_commands_against_mock_and_offline() {
    let mock = MockPoolServer::start().await;
    let cfg = mock.cfg();
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-test");

    let cmd = parse_pool_v022_command("/usage").expect("parse usage");
    execute_pool_v022_command_with(&mut state, &cfg, cmd, unused_runner).await;
    let last = state.feed.last().expect("feed entry");
    assert_eq!(last.kind, FeedKind::Engine);
    assert!(last.body.contains("calls=8"));
    assert!(last.body.contains("tokens=1000"));
    assert!(last.body.contains("cache_hit=75.0%"));
    assert!(last.body.contains("demo-model"));

    let cmd = parse_pool_v022_command("/profile").expect("parse profile get");
    execute_pool_v022_command_with(&mut state, &cfg, cmd, unused_runner).await;
    assert!(
        state
            .feed
            .last()
            .expect("feed")
            .body
            .contains("profile=balanced")
    );

    let cmd = parse_pool_v022_command("/profile turbo").expect("parse invalid");
    execute_pool_v022_command_with(&mut state, &cfg, cmd, unused_runner).await;
    let bad = state.feed.last().expect("feed");
    assert_eq!(bad.kind, FeedKind::Error);
    assert!(bad.body.contains("/profile <light|balanced|full>"));
    assert_eq!(mock.post_calls.load(Ordering::SeqCst), 0);

    let cmd = parse_pool_v022_command("/profile full").expect("parse full");
    execute_pool_v022_command_with(&mut state, &cfg, cmd, unused_runner).await;
    assert!(
        state
            .feed
            .last()
            .expect("feed")
            .body
            .contains("profile=full")
    );
    assert_eq!(*mock.profile.lock().expect("lock"), "full");

    // Offline port returns honest error without panic.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let dead_port = dead_listener.local_addr().expect("addr").port();
    drop(dead_listener);
    let dead_cfg = PoolV022Config {
        engine_url: format!("http://127.0.0.1:{dead_port}"),
        timeout_ms: 800,
        ..Default::default()
    };
    let cmd = parse_pool_v022_command("/usage").expect("parse usage");
    execute_pool_v022_command_with(&mut state, &dead_cfg, cmd, unused_runner).await;
    assert_eq!(state.feed.last().expect("feed").kind, FeedKind::Error);
}

#[tokio::test]
async fn estop_requires_confirm_and_renders_mock_receipt() {
    let cfg = PoolV022Config::default();
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-test");
    let invoked = Arc::new(AtomicBool::new(false));
    let invoked_cb = Arc::clone(&invoked);

    let cmd = parse_pool_v022_command("/estop").expect("parse estop");
    execute_pool_v022_command_with(&mut state, &cfg, cmd, |_, _, _| {
        invoked_cb.store(true, Ordering::SeqCst);
        Err(soma_core::SomaError::Io("should not run".into()))
    })
    .await;
    assert!(!invoked.load(Ordering::SeqCst));
    let refusal = state.feed.last().expect("feed");
    assert_eq!(refusal.kind, FeedKind::Error);
    assert!(refusal.body.contains("/estop --confirm"));

    let ok_json = serde_json::to_vec(&json!({
        "ok": true,
        "stopped": true,
        "daemonIndependent": true,
        "summary": { "total": 1, "stopped": 1, "alreadyExited": 0, "stillAlive": 0, "unknown": 0 },
        "results": [{
            "runId": "job-7",
            "pid": 4321,
            "expectedCreateTime": 99,
            "stopped": true,
            "state": "stopped",
            "reason": "ok"
        }]
    }))
    .expect("json");
    let mut captured_args = Vec::new();
    let cmd = parse_pool_v022_command("/estop --run-id job-7 --confirm").expect("parse confirm");
    execute_pool_v022_command_with(&mut state, &cfg, cmd, |_, args, _| {
        captured_args = args.to_vec();
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: ok_json.clone(),
            stderr: Vec::new(),
            timed_out: false,
        })
    })
    .await;
    assert!(captured_args.contains(&"--run-id".to_string()));
    assert!(captured_args.contains(&"job-7".to_string()));
    let ok_entry = state.feed.last().expect("feed");
    assert_eq!(ok_entry.kind, FeedKind::Engine);
    assert!(ok_entry.body.contains("stopped=true"));
    assert!(ok_entry.body.contains("daemon_independent=true"));
    assert!(ok_entry.body.contains("job-7"));
}
