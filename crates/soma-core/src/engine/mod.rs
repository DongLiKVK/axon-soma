mod budget_guard;
mod client;
mod mission_mcp;
mod swarm;
mod types;
pub mod v022_bridge;

pub use budget_guard::*;
pub use client::*;
pub use mission_mcp::*;
pub use swarm::*;
pub use types::*;
pub use v022_bridge::*;

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Request, StatusCode, header::CONTENT_TYPE};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;
    use hyper_util::rt::TokioIo;
    use serde_json::{Value, json};

    #[test]
    fn human_intervention_is_distinct_from_stopping() {
        use SwarmWorkerState::*;
        for reason in [
            "Merge Conflict",
            "approval required",
            "paid_tier",
            "blocked",
        ] {
            assert_eq!(
                classify_swarm_worker_state("failed", None, Some(reason)),
                (NeedsHuman, Some(reason.to_owned()))
            );
        }
        for status in ["Cancelled", "stopped", "aborted", "killed"] {
            assert_eq!(
                classify_swarm_worker_state(status, None, None),
                (Stopped, None)
            );
        }
        assert_eq!(
            classify_swarm_worker_state("error", Some("stopped by user"), None).0,
            Stopped
        );
        assert_eq!(
            classify_swarm_worker_state("blocked", None, None).0,
            NeedsHuman
        );
        assert_eq!(classify_swarm_worker_state("timeout", None, None).0, Failed);
    }

    #[test]
    fn swarm_snapshot_combines_status_and_jobs_by_id() {
        let status: AxonEngineStatus = serde_json::from_value(json!({
            "ok": true, "port": 4771, "queuedJobs": 1, "freeReadonlyIdle": 1,
            "pool": {
                "summary": {"effectiveWriterConcurrency": 2, "effectiveGlobalConcurrency": 4,
                            "runningJobs": 2, "freeWriterIdle": 1},
                "readySlots": {"writer": ["w1", "w2"], "readonly": [{"slotId": "r1"}], "paid": ["p1"]},
                "degradedSlots": [{"id": "d1"}],
                "activeJobs": [{"jobId": "a", "slotId": "w1"}, {"jobId": "b", "slotId": "p1"}]
            }
        }))
        .unwrap();
        let jobs = json!({
            "active": [{"jobId": "a", "role": "writer", "slotId": "w1", "status": "running",
                        "ownedFiles": ["src/lib.rs"], "elapsedMs": 345,
                        "worktree": {"worktreePath": "/tmp/a", "diffBrief": {
                            "totalAdded": 7, "totalRemoved": 2, "files": ["src/lib.rs"]}}}],
            "recent": [{"job_id": "c", "state": "failed", "error": "merge conflict"},
                       {"id": "d", "status": "canceled"}],
            "jobs": [{"id": "e", "status": "pending"}, {"id": "d", "status": "canceled"}]
        });
        let view = project_swarm_state(&status, &jobs, 42);
        assert!(view.online);
        assert_eq!(view.captured_at_ms, 42);
        assert_eq!(view.effective_writer_concurrency, 2);
        assert_eq!(view.effective_global_concurrency, 4);
        assert_eq!((view.running_jobs, view.queued_jobs), (2, 1));
        assert_eq!((view.free_writer_idle, view.free_readonly_idle), (1, 1));
        assert_eq!((view.needs_human_count, view.stopped_count), (1, 1));
        assert_eq!(view.slots.len(), 5);
        assert!(view.slots[0].busy);
        assert_eq!(view.slots[0].active_job_id.as_deref(), Some("a"));
        assert!(!view.slots[1].busy);
        assert_eq!(view.slots[4].tier, "degraded");
        assert_eq!(view.workers.len(), 5);
        let writer = &view.workers[0];
        assert_eq!(writer.worktree_path.as_deref(), Some("/tmp/a"));
        assert_eq!(writer.owned_files, ["src/lib.rs"]);
        assert_eq!(writer.diff_summary.as_deref(), Some("+7 -2 (1 files)"));
        assert_eq!(writer.elapsed_ms, Some(345));
        assert_eq!(view.workers[4].state, SwarmWorkerState::Running);
        let fallback = project_swarm_state(&status, &json!([]), 43);
        assert_eq!(fallback.workers.len(), 2);
    }

    #[test]
    fn stage2_mission_dtos_serde_and_validation() {
        let req = AxonMissionRequest {
            action: AxonMissionAction::Run,
            mission_id: None,
            goal: Some("ship harness v3".to_string()),
            instruction: None,
            steer_mode: Some(AxonSteerMode::Amend),
            workspace_key: Some("d:/repo".to_string()),
            max_cost_tier: Some("free_pool".to_string()),
            pool_hints: Some(AxonPoolRaceHints {
                race: Some(2),
                hedge_after_ms: Some(90_000),
                context_symbols: vec!["SessionBridge".to_string()],
                verify_command: Some("cargo test".to_string()),
            }),
        };
        req.validate().expect("valid run mission");
        let serialized = serde_json::to_string(&req).expect("serialize");
        let decoded: AxonMissionRequest = serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(decoded, req);

        // Missing goal on Run rejected.
        let bad_run = AxonMissionRequest {
            action: AxonMissionAction::Run,
            mission_id: None,
            goal: Some("  ".to_string()),
            instruction: None,
            steer_mode: None,
            workspace_key: None,
            max_cost_tier: None,
            pool_hints: None,
        };
        assert!(bad_run.validate().is_err());

        // Steer requires both mission_id and instruction.
        let bad_steer = AxonMissionRequest {
            action: AxonMissionAction::Steer,
            mission_id: Some("m-1".to_string()),
            goal: None,
            instruction: None,
            steer_mode: Some(AxonSteerMode::Restart),
            workspace_key: None,
            max_cost_tier: None,
            pool_hints: None,
        };
        assert!(bad_steer.validate().is_err());

        // Dispatch params omit empty optional Stage-2 hints.
        let minimal = AxonDispatchParams {
            prompt: "hi".to_string(),
            ..AxonDispatchParams::default()
        };
        let min_json = serde_json::to_value(&minimal).expect("min json");
        assert!(min_json.get("race").is_none());
        assert!(min_json.get("hedge_after_ms").is_none());
        assert!(min_json.get("context_symbols").is_none());
        assert!(min_json.get("verify_command").is_none());
    }

    #[tokio::test]
    async fn stage2_mission_and_dispatch_hints_loopback_mock() {
        use http::Response;
        use hyper::server::conn::http1;
        use hyper::service::service_fn;
        use std::convert::Infallible;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let captured: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let task = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = Arc::clone(&captured_srv);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let cap = Arc::clone(&cap);
                        async move {
                            let method = req.method().to_string();
                            let path = req.uri().path().to_string();
                            let body = req.into_body().collect().await.expect("body").to_bytes();
                            let json_body: Value =
                                serde_json::from_slice(&body).unwrap_or(Value::Null);
                            cap.lock()
                                .expect("lock")
                                .push((method, path.clone(), json_body));
                            let resp = if path == "/mcp" {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "result": { "structuredContent": { "ok": true, "jobId": "job_stage2" } }
                                })
                            } else {
                                json!({ "ok": true, "missionId": "m-42", "state": "running" })
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(
                                        serde_json::to_vec(&resp).unwrap(),
                                    )))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let client = AxonEngineClient::new(AxonEngineConfig {
            base_url: format!("http://{addr}"),
            mcp_token: None,
            timeout_ms: 5_000,
        })
        .expect("client");

        let m_res = client
            .mission(&AxonMissionRequest {
                action: AxonMissionAction::Run,
                mission_id: None,
                goal: Some("verify seam".to_string()),
                instruction: None,
                steer_mode: None,
                workspace_key: Some("d:/repo".to_string()),
                max_cost_tier: Some("free_pool".to_string()),
                pool_hints: Some(AxonPoolRaceHints {
                    race: Some(2),
                    hedge_after_ms: Some(45_000),
                    context_symbols: vec!["BridgeEvent".to_string()],
                    verify_command: Some("cargo test".to_string()),
                }),
            })
            .await
            .expect("mission");
        assert_eq!(m_res["missionId"], "m-42");

        let w_res = client.mission_watch("m-42").await.expect("watch");
        assert_eq!(w_res["state"], "running");

        let d_res = client
            .dispatch(AxonDispatchParams {
                prompt: "check".to_string(),
                race: Some(2),
                hedge_after_ms: Some(90_000),
                context_symbols: vec!["Foo".to_string()],
                verify_command: Some("cargo check".to_string()),
                ..AxonDispatchParams::default()
            })
            .await
            .expect("dispatch");
        assert_eq!(d_res["jobId"], "job_stage2");

        let log = captured.lock().expect("log");
        assert_eq!(log.len(), 3);
        assert!(log.iter().any(|(m, p, b)| m == "POST"
            && p == "/api/mission"
            && b["action"] == "run"
            && b["poolHints"]["race"] == 2));
        assert!(
            log.iter()
                .any(|(m, p, _)| m == "GET" && p == "/api/mission/m-42")
        );
        assert!(log.iter().any(|(m, p, b)| m == "POST"
            && p == "/mcp"
            && b["params"]["arguments"]["race"] == 2
            && b["params"]["arguments"]["hedgeAfterMs"] == 90_000));

        task.abort();
    }
}
