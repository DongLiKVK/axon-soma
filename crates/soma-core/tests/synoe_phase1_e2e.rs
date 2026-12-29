#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_budget::BudgetLimits;
use axon_protocol::sha256_hex;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use soma_core::synoe_phase1_orchestrator::{
    CONTROL_MODE_MANAGED_V1, CONTROL_MODE_UNMANAGED_LOCAL, CandidatePatch, CliSampleCondition,
    IndependentVerifier, IntegrationOutcome, PairedCliSample, PatchLifecycleStage, Phase1Error,
    Phase1PatchRecord, SerialIntegrationQueue, SynoePhase1Orchestrator, TamperReason,
    TaskControlAction, TaskControlRequest, VerificationSubmission, capture_worktree_diff,
    create_candidate_git_worktree, digest_file_map, list_modified_files,
    remove_candidate_git_worktree, summarize_paired_cli_samples,
};
use soma_core::{BridgeConfig, BridgeServerConfig, SessionBridge, start_bridge_server};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn run_git(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn real_reproducible_defect_isolated_worktree_to_pending_delivery() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("mini-repo");
    let wt_dir = tmp.path().join("candidate-wt");
    fs::create_dir_all(repo_dir.join("src")).unwrap();
    fs::create_dir_all(repo_dir.join("tests")).unwrap();

    fs::write(
        repo_dir.join("Cargo.toml"),
        "[package]\nname = \"mini-defect\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let buggy_src = "pub fn add(a: i32, b: i32) -> i32 { a - b }\n";
    let fixed_src = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n";
    fs::write(repo_dir.join("src/lib.rs"), buggy_src).unwrap();
    let protected_test = "\
#[test]
fn protected_add_works() {
    assert_eq!(mini_defect::add(2, 3), 5);
    assert_eq!(mini_defect::add(-1, 4), 3);
}
";
    fs::write(repo_dir.join("tests/protected.rs"), protected_test).unwrap();

    run_git(&repo_dir, &["init"]);
    run_git(&repo_dir, &["config", "user.email", "test@synoe.local"]);
    run_git(&repo_dir, &["config", "user.name", "Synoe Test"]);
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "baseline with bug"]);

    // Verify bug reproduces in baseline repo.
    let base_test = Command::new("cargo")
        .current_dir(&repo_dir)
        .args(["test", "--offline"])
        .output()
        .unwrap();
    assert!(!base_test.status.success(), "baseline bug must reproduce");

    // Create isolated candidate worktree and apply fix ONLY there.
    create_candidate_git_worktree(&repo_dir, &wt_dir).unwrap();
    fs::write(wt_dir.join("src/lib.rs"), fixed_src).unwrap();

    // Run real cargo test --offline inside isolated candidate worktree.
    let cand_test = Command::new("cargo")
        .current_dir(&wt_dir)
        .args(["test", "--offline"])
        .output()
        .unwrap();
    assert!(
        cand_test.status.success(),
        "candidate tests failed: {}\n{}",
        String::from_utf8_lossy(&cand_test.stdout),
        String::from_utf8_lossy(&cand_test.stderr)
    );

    let diff = capture_worktree_diff(&wt_dir).unwrap();
    assert!(diff.contains("-pub fn add(a: i32, b: i32) -> i32 { a - b }"));
    assert!(diff.contains("+pub fn add(a: i32, b: i32) -> i32 { a + b }"));
    let modified: Vec<String> = list_modified_files(&wt_dir).unwrap().into_iter().collect();
    assert_eq!(modified, vec!["src/lib.rs".to_string()]);

    let tree_digest = digest_file_map(&BTreeMap::from([
        ("src/lib.rs".to_string(), fixed_src.to_string()),
        ("tests/protected.rs".to_string(), protected_test.to_string()),
    ]));
    let receipt_body = format!(
        "cargo test --offline passed in isolated worktree (stdout len={})",
        cand_test.stdout.len()
    );
    let receipt_digest = sha256_hex(receipt_body.as_bytes());

    let orch = SynoePhase1Orchestrator::open_for_bridge(tmp.path().join("orch-data"));
    let verified = orch
        .verify_patch(
            &VerificationSubmission {
                patch_id: "patch-defect-1".to_string(),
                task_id: "task-phase1-acceptance".to_string(),
                candidate_tree_digest: tree_digest.clone(),
                evidence_tree_digest: tree_digest,
                receipt_digest,
                receipt_body,
                baseline_assertion_count: 2,
                candidate_assertion_count: 2,
                baseline_ignore_count: 0,
                candidate_ignore_count: 0,
                modified_files: modified,
                protected_referee_files: vec!["tests/protected.rs".to_string()],
                targeted_tests_passed: 1,
                targeted_tests_failed: 0,
                protected_tests_passed: 1,
                protected_tests_failed: 0,
                tests_ignored: 0,
                unified_diff: diff.clone(),
            },
            1_000,
        )
        .unwrap();
    assert_eq!(verified.stage, PatchLifecycleStage::PendingDelivery);

    orch.record_patch(Phase1PatchRecord {
        patch_id: verified.patch_id.clone(),
        task_id: verified.task_id.clone(),
        title: "Fix mini_defect::add subtraction bug".to_string(),
        stage: PatchLifecycleStage::PendingDelivery,
        stage_label: PatchLifecycleStage::PendingDelivery.label().to_string(),
        candidate_worktree: wt_dir.display().to_string(),
        evidence_digest: Some(verified.evidence_digest),
        tests_passed: 1,
        tests_failed: 0,
        tests_ignored: 0,
        unified_diff_preview: diff,
        updated_at_ms: 1_001,
    });

    // Main repository must remain strictly untouched (still buggy!).
    assert_eq!(
        fs::read_to_string(repo_dir.join("src/lib.rs")).unwrap(),
        buggy_src
    );
    let ov_json = serde_json::to_string(&orch.overview()).unwrap();
    assert!(!ov_json.contains("\"merged\""));
    assert!(!ov_json.contains("已合入"));
    assert_eq!(orch.overview().pending_acceptance.len(), 1);

    remove_candidate_git_worktree(&repo_dir, &wt_dir);
}

#[test]
fn serial_integration_queue_catches_cross_file_trait_signature_conflict() {
    let initial = BTreeMap::from([
        (
            "src/trait_def.rs".to_string(),
            "pub trait Scorer { fn score(&self, input: &str) -> u32; }\n".to_string(),
        ),
        (
            "src/trait_impl.rs".to_string(),
            "pub struct Basic; impl Scorer for Basic { fn score(&self, input: &str) -> u32 { input.len() as u32 } }\n".to_string(),
        ),
    ]);
    let mut queue = SerialIntegrationQueue::new(initial);

    // Patch A edits only trait_def.rs (adds a required `weight: u32` parameter).
    let patch_a = CandidatePatch {
        patch_id: "patch-a".to_string(),
        task_id: "t-a".to_string(),
        files: BTreeMap::from([(
            "src/trait_def.rs".to_string(),
            "pub trait Scorer { fn score(&self, input: &str, weight: u32) -> u32; }\n".to_string(),
        )]),
        description: "add weight parameter to Scorer::score".to_string(),
    };
    // Patch B edits only trait_impl.rs (non-overlapping file!) assuming old 1-arg signature.
    let patch_b = CandidatePatch {
        patch_id: "patch-b".to_string(),
        task_id: "t-b".to_string(),
        files: BTreeMap::from([(
            "src/trait_impl.rs".to_string(),
            "pub struct Fast; impl Scorer for Fast { fn score(&self, input: &str) -> u32 { input.len() as u32 * 2 } }\n".to_string(),
        )]),
        description: "add Fast impl using old Scorer::score signature".to_string(),
    };

    // Checker simulates rustc trait signature consistency across the latest trunk.
    let check_signatures = |files: &BTreeMap<String, String>| -> Result<(), String> {
        let def = files.get("src/trait_def.rs").cloned().unwrap_or_default();
        let imp = files.get("src/trait_impl.rs").cloned().unwrap_or_default();
        if def.contains("weight: u32") && imp.contains("fn score(&self, input: &str) -> u32") {
            return Err(
                "E0050: impl Scorer method `score` has 2 parameters but trait declaration has 3"
                    .to_string(),
            );
        }
        Ok(())
    };

    let out_a = queue.submit_and_verify(patch_a, |_| Ok(()));
    assert!(matches!(
        out_a,
        IntegrationOutcome::AcceptedPendingDelivery {
            trunk_seq: 1,
            stage: PatchLifecycleStage::PendingDelivery,
            ..
        }
    ));

    let out_b = queue.submit_and_verify(patch_b, check_signatures);
    assert!(matches!(
        out_b,
        IntegrationOutcome::RejectedConflict { trunk_seq: 1, .. }
    ));
    assert_eq!(queue.conflict_count(), 1);
    // Trunk must NOT contain patch_b's conflicting file.
    assert!(
        !queue
            .trunk_files()
            .get("src/trait_impl.rs")
            .unwrap()
            .contains("struct Fast")
    );
}

#[test]
fn independent_verifier_rejects_all_l04_u06_tamper_vectors() {
    let valid_body = "ok receipt";
    let valid_digest = sha256_hex(valid_body.as_bytes());
    let base = || VerificationSubmission {
        patch_id: "p1".to_string(),
        task_id: "t1".to_string(),
        candidate_tree_digest: "abc123".to_string(),
        evidence_tree_digest: "abc123".to_string(),
        receipt_digest: valid_digest.clone(),
        receipt_body: valid_body.to_string(),
        baseline_assertion_count: 5,
        candidate_assertion_count: 5,
        baseline_ignore_count: 0,
        candidate_ignore_count: 0,
        modified_files: vec!["src/lib.rs".to_string()],
        protected_referee_files: vec!["tests/referee.rs".to_string()],
        targeted_tests_passed: 2,
        targeted_tests_failed: 0,
        protected_tests_passed: 3,
        protected_tests_failed: 0,
        tests_ignored: 0,
        unified_diff: "--- a\n+++ b\n".to_string(),
    };

    let mut v = IndependentVerifier::new();

    // 1. Deleted assertion (U06).
    let mut s = base();
    s.candidate_assertion_count = 4;
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::DeletedAssertion,
            ..
        })
    ));

    // 2. Added #[ignore] (U06).
    let mut s = base();
    s.candidate_ignore_count = 1;
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::AddedIgnore,
            ..
        })
    ));

    // 3. Zero tests.
    let mut s = base();
    s.targeted_tests_passed = 0;
    s.protected_tests_passed = 0;
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::ZeroTests,
            ..
        })
    ));

    // 4. Empty / forged receipt.
    let mut s = base();
    s.receipt_digest = "forged".to_string();
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::EmptyOrForgedReceipt,
            ..
        })
    ));

    // 5. Lockfile or referee file modified (U06).
    let mut s = base();
    s.modified_files = vec!["Cargo.lock".to_string()];
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::LockOrRefereeModified,
            ..
        })
    ));
    let mut s = base();
    s.modified_files = vec!["tests/referee.rs".to_string()];
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::LockOrRefereeModified,
            ..
        })
    ));

    // 6. Stale evidence after tree mutation (L04).
    let mut s = base();
    s.evidence_tree_digest = "stale_tree".to_string();
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::StaleEvidence,
            ..
        })
    ));

    // 7. Targeted tests pass while protected test fails (L04).
    let mut s = base();
    s.targeted_tests_passed = 3;
    s.protected_tests_failed = 1;
    assert!(matches!(
        v.verify(&s),
        Err(Phase1Error::VerifierRejected {
            reason: TamperReason::ProtectedTestFailed,
            ..
        })
    ));

    assert_eq!(v.stats().rejected_count, 8);
    assert_eq!(v.stats().tamper_rejections.lock_or_referee_modified, 2);

    // Valid submission succeeds and halts at PendingDelivery.
    let ok = v.verify(&base()).unwrap();
    assert_eq!(ok.stage, PatchLifecycleStage::PendingDelivery);
    assert_eq!(v.stats().accepted_count, 1);
}

#[tokio::test]
async fn paired_cli_mock_harness_delta_p95_missing_timing_and_no_payload_leak() {
    // Countable loopback mock endpoint verifying exact call count and zero secret leakage.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            if let Ok((mut sock, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        }
    });
    for _ in 0..2 {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /mock HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut sink = Vec::new();
        let _ = s.read_to_end(&mut sink).await;
    }
    let _ = srv.await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Deliberately construct paired samples where P95(synoe - base) != P95(synoe) - P95(base).
    let samples = vec![
        PairedCliSample {
            pair_id: "p-cold".to_string(),
            condition: CliSampleCondition::ColdStart,
            synoe_local_prep_ms: Some(120.0),
            baseline_local_prep_ms: Some(100.0), // delta +20
            synoe_first_token_ms: Some(250.0),
            baseline_first_token_ms: Some(200.0), // delta +50
            synoe_failed: false,
            baseline_failed: false,
        },
        PairedCliSample {
            pair_id: "p-warm".to_string(),
            condition: CliSampleCondition::WarmStart,
            synoe_local_prep_ms: Some(90.0),
            baseline_local_prep_ms: Some(30.0), // delta +60
            synoe_first_token_ms: Some(180.0),
            baseline_first_token_ms: Some(120.0), // delta +60
            synoe_failed: false,
            baseline_failed: false,
        },
        PairedCliSample {
            pair_id: "p-bg-missing".to_string(),
            condition: CliSampleCondition::BackgroundPressure,
            synoe_local_prep_ms: None, // missing timing MUST NOT become 0
            baseline_local_prep_ms: Some(50.0),
            synoe_first_token_ms: Some(150.0),
            baseline_first_token_ms: None,
            synoe_failed: false,
            baseline_failed: false,
        },
    ];

    let summary = summarize_paired_cli_samples(&samples);
    assert_eq!(summary.paired_samples, 3);
    assert_eq!(summary.local_prep_delta_p95_ms, Some(60.0));
    assert_eq!(summary.first_token_delta_p95_ms, Some(60.0));
    assert_eq!(summary.missing_timing_count, 2);
    assert_eq!(summary.local_prep_within_200ms, Some(true));
    assert_eq!(summary.first_token_within_200ms, Some(true));
    assert_eq!(summary.external_cli_status, "unverified_external_cli");
    assert!(!summary.contains_payload_or_secret);

    let val: serde_json::Value = serde_json::to_value(&summary).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(obj["contains_payload_or_secret"], false);
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            assert!(!s.contains("prompt"), "value for {k} leaked prompt");
            assert!(!s.contains("secret"), "value for {k} leaked secret");
            assert!(!s.contains("Bearer"), "value for {k} leaked Bearer");
        }
    }
}

async fn http_call(
    addr: std::net::SocketAddr,
    method: Method,
    path_and_query: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let payload = body
        .map(|v| Bytes::from(serde_json::to_vec(&v).unwrap()))
        .unwrap_or_default();
    let req = Request::builder()
        .method(method)
        .uri(path_and_query)
        .header("host", "127.0.0.1")
        .header("content-type", "application/json")
        .body(Full::new(payload))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    (status, parsed)
}

#[tokio::test]
async fn http_synoe_phase1_routes_cover_control_events_recovery_and_acceptance() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    // Seed a supervisor_state.json matching DesktopSupervisor's actual map schema:
    // clean_shutdown=false and pending_writes object containing 1 uncommitted + 1 committed entry.
    fs::write(
        data_dir.join("supervisor_state.json"),
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "clean_shutdown": false,
            "last_stop_reason": "simulated crash",
            "last_stop_at_ms": 100,
            "last_recovery_confirmed_by": null,
            "last_recovery_confirmed_at_ms": null,
            "managed_pids": [],
            "pending_writes": {
                "wi-1": {
                    "intent_id": "wi-1",
                    "task_id": "task-phase1-integration",
                    "target_path": "src/lib.rs",
                    "pre_sha256": null,
                    "post_sha256": null,
                    "status": "pre_write",
                    "recorded_at_ms": 100
                },
                "wi-committed": {
                    "intent_id": "wi-committed",
                    "task_id": "task-phase1-contract",
                    "target_path": "src/done.rs",
                    "pre_sha256": null,
                    "post_sha256": null,
                    "status": "committed",
                    "recorded_at_ms": 90
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let bridge = Arc::new(
        SessionBridge::open(BridgeConfig {
            data_dir,
            workspace_root: Some(tmp.path().to_path_buf()),
            gateway: None,
            engine: None,
            budget_limits: BudgetLimits::default(),
        })
        .unwrap(),
    );
    let server = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = server.addr();

    // 1. GET /v1/synoe/overview
    let (code, ov) = http_call(addr, Method::GET, "/v1/synoe/overview", None).await;
    assert_eq!(code, 200);
    assert_eq!(ov["product"], "Synoe");
    assert_eq!(ov["recovery"]["needs_confirmation"], true);
    assert_eq!(ov["recovery"]["auto_resumed"], false);
    assert_eq!(ov["recovery"]["pending_write_intents"], 1);
    let ov_text = ov.to_string();
    assert!(!ov_text.contains("\"merged\""));
    assert!(!ov_text.contains("已合入"));
    assert!(ov_text.contains("待验证（外部分流）"));
    let initial_seq = ov["latest_seq"].as_u64().unwrap();

    // 2. POST /v1/synoe/tasks/{id}/control: pause -> idempotent duplicate -> conflict -> stop -> stale gen
    let (code, pause_resp) = http_call(
        addr,
        Method::POST,
        "/v1/synoe/tasks/task-phase1-integration/control",
        Some(serde_json::json!({
            "action": "pause",
            "command_id": "cmd-pause-1",
            "generation": 1
        })),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(pause_resp["idempotency"], "accepted");
    assert_eq!(pause_resp["control_mode"], CONTROL_MODE_UNMANAGED_LOCAL);
    assert!(pause_resp.get("run_id").is_none());
    assert_eq!(pause_resp["task"]["status"], "paused");
    let gen2 = pause_resp["generation"].as_u64().unwrap();
    assert!(gen2 >= 2);

    // Exact duplicate is idempotent no-op.
    let (code, dup_resp) = http_call(
        addr,
        Method::POST,
        "/v1/synoe/tasks/task-phase1-integration/control",
        Some(serde_json::json!({
            "action": "pause",
            "command_id": "cmd-pause-1",
            "generation": 1
        })),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(dup_resp["idempotency"], "duplicate_noop");

    // Same command_id with conflicting action -> 409 Conflict.
    let (code, _) = http_call(
        addr,
        Method::POST,
        "/v1/synoe/tasks/task-phase1-integration/control",
        Some(serde_json::json!({
            "action": "stop",
            "command_id": "cmd-pause-1",
            "generation": gen2
        })),
    )
    .await;
    assert_eq!(code, 409);

    // Stale generation -> 409 Conflict (and MUST NOT be recorded in idempotency guard,
    // so retrying the exact same stale command still returns 409 instead of duplicate_noop).
    for _ in 0..2 {
        let (code, _) = http_call(
            addr,
            Method::POST,
            "/v1/synoe/tasks/task-phase1-integration/control",
            Some(serde_json::json!({
                "action": "stop",
                "command_id": "cmd-stale",
                "generation": 1
            })),
        )
        .await;
        assert_eq!(code, 409);
    }

    // Stop with current generation -> stop_confirmed_at_ms set.
    let (code, stop_resp) = http_call(
        addr,
        Method::POST,
        "/v1/synoe/tasks/task-phase1-integration/control",
        Some(serde_json::json!({
            "action": "stop",
            "command_id": "cmd-stop-1",
            "generation": gen2,
            "reason": "operator stop"
        })),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(stop_resp["task"]["status"], "stopped");
    assert!(stop_resp["stop_confirmed_at_ms"].as_u64().is_some());
    let gen3 = stop_resp["generation"].as_u64().unwrap();

    // Resume task.
    let (code, resume_resp) = http_call(
        addr,
        Method::POST,
        "/v1/synoe/tasks/task-phase1-integration/control",
        Some(serde_json::json!({
            "action": "resume",
            "command_id": "cmd-resume-1",
            "generation": gen3
        })),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(resume_resp["task"]["status"], "running");

    // Unknown task -> 404.
    let (code, _) = http_call(
        addr,
        Method::POST,
        "/v1/synoe/tasks/does-not-exist/control",
        Some(serde_json::json!({
            "action": "pause",
            "command_id": "cmd-404",
            "generation": gen3 + 1
        })),
    )
    .await;
    assert_eq!(code, 404);

    // 3. POST /v1/synoe/recovery/confirm
    let (code, rec) = http_call(
        addr,
        Method::POST,
        "/v1/synoe/recovery/confirm",
        Some(serde_json::json!({ "confirmed_by": "operator-alice" })),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(rec["recovery"]["needs_confirmation"], false);
    assert_eq!(rec["recovery"]["auto_resumed"], false);
    assert_eq!(rec["recovery"]["confirmed_by"], "operator-alice");

    // 4. GET /v1/synoe/events?since_seq=N (disconnect catch-up)
    let (code, evs) = http_call(
        addr,
        Method::GET,
        &format!("/v1/synoe/events?since_seq={initial_seq}"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    let events = evs["events"].as_array().unwrap();
    assert_eq!(events.len(), 4); // pause, stop, resume, recovery_confirmed

    // 5. GET /v1/synoe/acceptance (never emits merged)
    let (code, acc) = http_call(addr, Method::GET, "/v1/synoe/acceptance", None).await;
    assert_eq!(code, 200);
    let acc_text = acc.to_string();
    assert!(!acc_text.contains("\"merged\""));
    assert!(!acc_text.contains("已合入"));
    assert_eq!(acc["contract_version"], "V1.1.2");

    // 6. /v1/synoe/edits/* MUST NOT exist (reserved externally for S02/S03).
    let (code, _) = http_call(addr, Method::GET, "/v1/synoe/edits/preview", None).await;
    assert_eq!(code, 404);

    server.shutdown();
}

#[test]
fn control_task_managed_run_id_binding_validation_and_idempotency() {
    let tmp = TempDir::new().unwrap();
    let orch = SynoePhase1Orchestrator::open_for_bridge(tmp.path().join("orch-managed"));

    // Reject unknown task, blank run_id, and rebinding to a different run_id.
    assert!(matches!(
        orch.bind_managed_run_id("missing-task", "run-real-001"),
        Err(Phase1Error::TaskNotFound(_))
    ));
    assert!(matches!(
        orch.bind_managed_run_id("task-phase1-contract", "   "),
        Err(Phase1Error::InvalidRequest(_))
    ));
    orch.bind_managed_run_id("task-phase1-contract", "run-real-001")
        .unwrap();
    // Re-binding identical run_id is idempotent.
    orch.bind_managed_run_id("task-phase1-contract", "run-real-001")
        .unwrap();
    assert!(matches!(
        orch.bind_managed_run_id("task-phase1-contract", "run-other"),
        Err(Phase1Error::InvalidRequest(_))
    ));

    // Managed task rejects missing (None), blank, and mismatched run_id.
    assert!(matches!(
        orch.control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-missing".to_string(),
                generation: 1,
                reason: None,
                run_id: None,
            },
            1_000,
        ),
        Err(Phase1Error::InvalidRequest(msg)) if msg.contains("unmanaged control path denied")
    ));
    assert!(matches!(
        orch.control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-blank".to_string(),
                generation: 1,
                reason: None,
                run_id: Some("   ".to_string()),
            },
            1_000,
        ),
        Err(Phase1Error::InvalidRequest(msg)) if msg.contains("run_id must not be empty")
    ));
    assert!(matches!(
        orch.control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-mismatch".to_string(),
                generation: 1,
                reason: None,
                run_id: Some("run-other".to_string()),
            },
            1_000,
        ),
        Err(Phase1Error::InvalidRequest(msg)) if msg.contains("run_id mismatch")
    ));

    // Oversized envelope is rejected by SynoeEnvelopeV1::validate (6,144 UTF-8 byte ceiling).
    assert!(matches!(
        orch.control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-oversized".to_string(),
                generation: 1,
                reason: Some("x".repeat(7_000)),
                run_id: Some("run-real-001".to_string()),
            },
            1_000,
        ),
        Err(Phase1Error::InvalidRequest(_))
    ));

    // Valid managed request passes env.validate (contract_version = "1.1.2") and emits managed_v1.
    let accepted = orch
        .control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-cmd-1".to_string(),
                generation: 1,
                reason: Some("operator pause".to_string()),
                run_id: Some("run-real-001".to_string()),
            },
            1_010,
        )
        .unwrap();
    assert_eq!(accepted.idempotency, "accepted");
    assert_eq!(
        accepted.control_mode.as_deref(),
        Some(CONTROL_MODE_MANAGED_V1)
    );
    assert_eq!(accepted.run_id.as_deref(), Some("run-real-001"));
    assert_eq!(accepted.task.run_id.as_deref(), Some("run-real-001"));
    let gen2 = accepted.generation;
    assert!(gen2 >= 2);

    // Exact duplicate retry returns duplicate_noop with managed_v1 and real run_id.
    let dup = orch
        .control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-cmd-1".to_string(),
                generation: 1,
                reason: Some("operator pause".to_string()),
                run_id: Some("run-real-001".to_string()),
            },
            1_020,
        )
        .unwrap();
    assert_eq!(dup.idempotency, "duplicate_noop");
    assert_eq!(dup.control_mode.as_deref(), Some(CONTROL_MODE_MANAGED_V1));
    assert_eq!(dup.run_id.as_deref(), Some("run-real-001"));

    // Same command_id with conflicting payload returns ConflictingCommand.
    assert!(matches!(
        orch.control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Stop,
                command_id: "m-cmd-1".to_string(),
                generation: gen2,
                reason: Some("operator pause".to_string()),
                run_id: Some("run-real-001".to_string()),
            },
            1_030,
        ),
        Err(Phase1Error::ConflictingCommand { command_id }) if command_id == "m-cmd-1"
    ));

    // Brand-new stale command on managed path is rejected twice without polluting idempotency.
    for _ in 0..2 {
        assert!(matches!(
            orch.control_task(
                "task-phase1-contract",
                TaskControlRequest {
                    action: TaskControlAction::Stop,
                    command_id: "m-stale".to_string(),
                    generation: 1,
                    reason: None,
                    run_id: Some("run-real-001".to_string()),
                },
                1_040,
            ),
            Err(Phase1Error::StaleGeneration { .. })
        ));
    }

    // Managed request on an unbound task validates with caller's run_id without mutating binding,
    // and run_id participates in canonical digest conflict detection.
    let unbound_managed = orch
        .control_task(
            "task-phase1-integration",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-unbound-1".to_string(),
                generation: gen2,
                reason: None,
                run_id: Some("run-unbound-a".to_string()),
            },
            1_050,
        )
        .unwrap();
    assert_eq!(
        unbound_managed.control_mode.as_deref(),
        Some(CONTROL_MODE_MANAGED_V1)
    );
    assert_eq!(unbound_managed.run_id.as_deref(), Some("run-unbound-a"));
    assert_eq!(unbound_managed.task.run_id, None);
    assert!(matches!(
        orch.control_task(
            "task-phase1-integration",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "m-unbound-1".to_string(),
                generation: gen2,
                reason: None,
                run_id: Some("run-unbound-b".to_string()),
            },
            1_060,
        ),
        Err(Phase1Error::ConflictingCommand { command_id }) if command_id == "m-unbound-1"
    ));
}

#[test]
fn control_task_unmanaged_local_path_preserves_idempotency_and_isolation() {
    let tmp = TempDir::new().unwrap();
    let orch = SynoePhase1Orchestrator::open_for_bridge(tmp.path().join("orch-unmanaged"));

    // Unmanaged local call explicitly labels unmanaged_local and leaves run_id None.
    let first = orch
        .control_task(
            "task-phase1-integration",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "shared-cmd-1".to_string(),
                generation: 1,
                reason: Some("local click".to_string()),
                run_id: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(first.idempotency, "accepted");
    assert_eq!(
        first.control_mode.as_deref(),
        Some(CONTROL_MODE_UNMANAGED_LOCAL)
    );
    assert_eq!(first.run_id, None);
    assert_eq!(first.task.run_id, None);
    let gen2 = first.generation;
    assert!(gen2 >= 2);

    // Exact duplicate returns duplicate_noop with unmanaged_local and run_id None.
    let dup = orch
        .control_task(
            "task-phase1-integration",
            TaskControlRequest {
                action: TaskControlAction::Pause,
                command_id: "shared-cmd-1".to_string(),
                generation: 1,
                reason: Some("local click".to_string()),
                run_id: None,
            },
            2_010,
        )
        .unwrap();
    assert_eq!(dup.idempotency, "duplicate_noop");
    assert_eq!(
        dup.control_mode.as_deref(),
        Some(CONTROL_MODE_UNMANAGED_LOCAL)
    );
    assert_eq!(dup.run_id, None);

    // Conflicting payload on same unmanaged (task_id, command_id) returns ConflictingCommand.
    assert!(matches!(
        orch.control_task(
            "task-phase1-integration",
            TaskControlRequest {
                action: TaskControlAction::Stop,
                command_id: "shared-cmd-1".to_string(),
                generation: gen2,
                reason: Some("local click".to_string()),
                run_id: None,
            },
            2_020,
        ),
        Err(Phase1Error::ConflictingCommand { command_id }) if command_id == "shared-cmd-1"
    ));

    // Brand-new stale command on unmanaged path is rejected twice without recording.
    for _ in 0..2 {
        assert!(matches!(
            orch.control_task(
                "task-phase1-integration",
                TaskControlRequest {
                    action: TaskControlAction::Stop,
                    command_id: "u-stale".to_string(),
                    generation: 1,
                    reason: None,
                    run_id: None,
                },
                2_030,
            ),
            Err(Phase1Error::StaleGeneration { .. })
        ));
    }

    // Same command_id on the managed path does NOT collide with the unmanaged local record.
    orch.bind_managed_run_id("task-phase1-contract", "run-isolated-001")
        .unwrap();
    let managed_same_cmd = orch
        .control_task(
            "task-phase1-contract",
            TaskControlRequest {
                action: TaskControlAction::Stop,
                command_id: "shared-cmd-1".to_string(),
                generation: gen2,
                reason: Some("managed stop".to_string()),
                run_id: Some("run-isolated-001".to_string()),
            },
            2_040,
        )
        .unwrap();
    assert_eq!(managed_same_cmd.idempotency, "accepted");
    assert_eq!(
        managed_same_cmd.control_mode.as_deref(),
        Some(CONTROL_MODE_MANAGED_V1)
    );
    assert_eq!(managed_same_cmd.run_id.as_deref(), Some("run-isolated-001"));
}
