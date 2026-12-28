#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axon_gateway::controlled_egress::{
    ControlledEgressConfig, ControlledEgressGate, CooldownConfig, CooldownReason, CostTier,
    CountableFakeEndpoint, DomainHealthSnapshot, EgressError, EgressPermit, EgressStage,
    FakeResponseSpec, FreePoolCredentials, HostCredentialVault, LockedModelAction, ModelLockPolicy,
    PaidCredentials, QuotaLimits, ReceiptSource, RequestPurpose, ReservationStatus,
    SettlementOutcome, SettlementReceipt, TrafficClass, now_unix_ms,
};

#[allow(clippy::too_many_arguments)]
fn permit(
    id: &str,
    task_id: &str,
    generation: u64,
    project_id: &str,
    model_id: &str,
    cost_tier: CostTier,
    max_tokens: u64,
    issued_at_ms: u64,
    purpose: RequestPurpose,
) -> EgressPermit {
    EgressPermit {
        permit_id: id.to_string(),
        task_id: task_id.to_string(),
        attempt_id: format!("att-{id}"),
        command_id: format!("cmd-{id}"),
        generation,
        project_id: project_id.to_string(),
        model_id: model_id.to_string(),
        cost_tier,
        max_tokens,
        issued_at_ms,
        expires_at_ms: issued_at_ms + 60_000,
        purpose,
    }
}

fn base_config(
    project_id: &str,
    allowed_domains: &[&str],
    free_max_tokens: u64,
    free_max_calls: u64,
) -> ControlledEgressConfig {
    let mut map = BTreeMap::new();
    map.insert(
        project_id.to_string(),
        allowed_domains
            .iter()
            .map(|d| d.to_ascii_lowercase())
            .collect::<BTreeSet<_>>(),
    );
    ControlledEgressConfig {
        initial_generation: 1,
        free_global_quota: QuotaLimits {
            max_tokens: free_max_tokens,
            max_calls: free_max_calls,
        },
        paid_global_quota: QuotaLimits::zero(),
        default_root_task_quota: None,
        project_allowed_domains: map,
        project_model_policies: BTreeMap::new(),
        default_model_policy: ModelLockPolicy::AnyAuthorized,
        cooldown: CooldownConfig::default(),
        paid_route_enabled: false,
    }
}

/// Exact L05 scenario over a real loopback CountableFakeEndpoint:
/// 200k free quota -> three independent 502s each reserving 60k -> 20k left ->
/// rejects 30k request pre-send -> late 10k settlement reconciles one 60k reservation ->
/// 70k left -> duplicate 10k receipt leaves 70k unchanged -> slot reclaimed, unknown not replayed.
#[tokio::test]
async fn l05_unknown_502_quota_conservation_late_settlement_and_duplicate_receipt() {
    let endpoint = CountableFakeEndpoint::start_scripted(vec![
        FakeResponseSpec::bad_gateway_unknown(),
        FakeResponseSpec::bad_gateway_unknown(),
        FakeResponseSpec::bad_gateway_unknown(),
    ])
    .await;
    let authority = endpoint.authority();
    let cfg = base_config("proj-l05", &[&authority], 200_000, 10);
    let gate = ControlledEgressGate::new(cfg, FreePoolCredentials::anonymous()).expect("gate");
    gate.register_root_task(
        "root-l05",
        QuotaLimits {
            max_tokens: 200_000,
            max_calls: 10,
        },
    );

    let t0 = 1_000_000;
    for i in 1..=3 {
        let p = permit(
            &format!("l05-req-{i}"),
            "root-l05",
            1,
            "proj-l05",
            "free-model",
            CostTier::FreePool,
            60_000,
            t0,
            RequestPurpose::Execution,
        );
        let resp = gate
            .execute_http_request(
                Some(p),
                endpoint.url(),
                TrafficClass::Foreground,
                b"{}".to_vec(),
                BTreeMap::new(),
                t0 + i,
            )
            .await
            .expect("502 response still returned");
        assert_eq!(resp.status, 502);
        // Concurrency slot must be reclaimed immediately after each 502.
        assert_eq!(gate.active_concurrency(&authority), 0);
        // Unknown request must never be auto-replayed.
        assert!(matches!(
            gate.check_replay_allowed(&format!("l05-req-{i}"), 1),
            Err(EgressError::UnknownRequestReplayBlocked { .. })
        ));
    }

    assert_eq!(endpoint.request_count(), 3);
    let after_three = gate.free_global_quota();
    assert_eq!(after_three.unknown_estimate_tokens, 180_000);
    assert_eq!(after_three.available_tokens(), 20_000);
    assert_eq!(after_three.unknown_calls, 3);
    let root_after_three = gate.root_task_quota("root-l05").expect("root quota");
    assert_eq!(root_after_three.available_tokens(), 20_000);

    // 4th request asking for 30k MUST be rejected pre-send without touching the endpoint.
    let p4 = permit(
        "l05-req-4",
        "root-l05",
        1,
        "proj-l05",
        "free-model",
        CostTier::FreePool,
        30_000,
        t0,
        RequestPurpose::Execution,
    );
    let err = gate
        .execute_http_request(
            Some(p4),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            t0 + 10,
        )
        .await
        .expect_err("30k request must be rejected with 20k available");
    assert!(matches!(
        err,
        EgressError::InsufficientQuota {
            needed: 30_000,
            available: 20_000,
            ..
        }
    ));
    assert_eq!(endpoint.request_count(), 3);

    // Late settlement receipt for request #1 confirms 10k actual usage -> 70k left.
    let late_receipt = SettlementReceipt {
        receipt_id: "rcpt-l05-1".to_string(),
        permit_id: "l05-req-1".to_string(),
        actual_tokens: 10_000,
        is_fault: true,
        source: ReceiptSource::ProviderLateSettlement,
        settled_at_ms: t0 + 5_000,
    };
    let settled = gate
        .settle_receipt(late_receipt.clone())
        .expect("late settle");
    assert_eq!(
        settled,
        SettlementOutcome::Settled {
            permit_id: "l05-req-1".to_string(),
            previous_held_tokens: 60_000,
            actual_tokens: 10_000,
            refunded_tokens: 50_000,
        }
    );
    let after_settle = gate.free_global_quota();
    assert_eq!(after_settle.available_tokens(), 70_000);
    assert_eq!(after_settle.unknown_estimate_tokens, 120_000);
    assert_eq!(after_settle.known_fault_tokens, 10_000);
    assert_eq!(
        gate.root_task_quota("root-l05")
            .expect("root")
            .available_tokens(),
        70_000
    );

    // Duplicate receipt leaves balance completely unchanged at 70k.
    let dup = gate.settle_receipt(late_receipt).expect("dup noop");
    assert_eq!(
        dup,
        SettlementOutcome::DuplicateNoop {
            permit_id: "l05-req-1".to_string(),
            receipt_id: "rcpt-l05-1".to_string(),
        }
    );
    assert_eq!(gate.free_global_quota().available_tokens(), 70_000);

    // Attempting replay of unknown request #2 via a new reserve still fails.
    let replay_p2 = permit(
        "l05-req-2",
        "root-l05",
        1,
        "proj-l05",
        "free-model",
        CostTier::FreePool,
        10_000,
        t0,
        RequestPurpose::Retry,
    );
    assert!(matches!(
        gate.reserve(
            Some(replay_p2),
            &authority,
            TrafficClass::Foreground,
            t0 + 6_000
        ),
        Err(EgressError::UnknownRequestReplayBlocked { .. })
    ));

    // Timeout auto-release on unknown free reservation is forbidden.
    assert!(matches!(
        gate.attempt_timeout_release("l05-req-2"),
        Err(EgressError::AutoReleaseForbidden { .. })
    ));

    endpoint.shutdown();
}

/// Paid reservations MUST NEVER be auto-released on timeout (U01).
#[test]
fn u01_paid_reservation_never_auto_released_on_timeout() {
    let mut cfg = base_config("proj-paid", &["paid.example.test:443"], 0, 0);
    cfg.paid_route_enabled = true;
    cfg.paid_global_quota = QuotaLimits {
        max_tokens: 100_000,
        max_calls: 5,
    };
    let gate = ControlledEgressGate::new(cfg, FreePoolCredentials::anonymous()).expect("gate");
    let t0 = 5_000;
    let p = permit(
        "paid-1",
        "task-paid",
        1,
        "proj-paid",
        "paid-model",
        CostTier::Paid,
        40_000,
        t0,
        RequestPurpose::Execution,
    );
    let _h = gate
        .reserve(
            Some(p),
            "paid.example.test:443",
            TrafficClass::Foreground,
            t0,
        )
        .expect("reserve paid");
    gate.authorize_send_handoff("paid-1", 1, t0 + 10)
        .expect("handoff");
    gate.record_timeout("paid-1", t0 + 5_000).expect("timeout");

    assert_eq!(gate.paid_global_quota().available_tokens(), 60_000);
    assert_eq!(gate.active_concurrency("paid.example.test:443"), 0);
    assert_eq!(
        gate.reservation("paid-1").expect("rec").status,
        ReservationStatus::UnknownHeldForReconciliation
    );
    assert!(matches!(
        gate.attempt_timeout_release("paid-1"),
        Err(EgressError::AutoReleaseForbidden { .. })
    ));

    // Restart snapshot must keep paid reservation held.
    let snap = gate.export_snapshot();
    let cfg2 = base_config("proj-paid", &["paid.example.test:443"], 0, 0);
    let gate2 = ControlledEgressGate::from_snapshot(cfg2, FreePoolCredentials::anonymous(), snap)
        .expect("restore");
    assert_eq!(gate2.paid_global_quota().available_tokens(), 60_000);
}

/// Stop barrier across Queued, PostReserve, PreSend, and MidStream states.
/// Verifies zero new sends after `stop_confirmed_at_ms`, individual enumeration of in-flight
/// requests, flush strictly AFTER egress close, and old generation non-replayability.
#[tokio::test]
async fn stop_barrier_across_all_four_stages_zero_sends_after_confirm() {
    let endpoint = CountableFakeEndpoint::start(|_| FakeResponseSpec::ok_usage(10)).await;
    let authority = endpoint.authority();
    let mut cfg = base_config("proj-stop", &[&authority], 100_000, 50);
    cfg.cooldown.max_concurrency_per_domain = 10;
    let gate = ControlledEgressGate::new(cfg, FreePoolCredentials::anonymous()).expect("gate");
    let now = now_unix_ms();

    let p_queued = permit(
        "st-queued",
        "t1",
        1,
        "proj-stop",
        "m1",
        CostTier::FreePool,
        1_000,
        now,
        RequestPurpose::Background,
    );
    let p_post_reserve = permit(
        "st-post-reserve",
        "t1",
        1,
        "proj-stop",
        "m1",
        CostTier::FreePool,
        1_000,
        now,
        RequestPurpose::Execution,
    );
    let p_pre_send = permit(
        "st-pre-send",
        "t1",
        1,
        "proj-stop",
        "m1",
        CostTier::FreePool,
        1_000,
        now,
        RequestPurpose::Execution,
    );
    let p_mid_stream = permit(
        "st-mid-stream",
        "t1",
        1,
        "proj-stop",
        "m1",
        CostTier::FreePool,
        1_000,
        now,
        RequestPurpose::Foreground,
    );

    let tok_queued = gate
        .enqueue_request(&p_queued, &authority, now)
        .expect("enqueue");
    let h_post = gate
        .reserve(
            Some(p_post_reserve.clone()),
            &authority,
            TrafficClass::Foreground,
            now,
        )
        .expect("post reserve");
    let h_pre = gate
        .reserve(
            Some(p_pre_send.clone()),
            &authority,
            TrafficClass::Foreground,
            now,
        )
        .expect("pre send reserve");
    gate.record_stage(&h_pre.permit.permit_id, EgressStage::PreSend);
    let h_mid = gate
        .reserve(
            Some(p_mid_stream.clone()),
            &authority,
            TrafficClass::Foreground,
            now,
        )
        .expect("mid stream reserve");
    gate.authorize_send_handoff(&h_mid.permit.permit_id, 1, now)
        .expect("mid stream handoff");

    let stop_ts = now_unix_ms();
    let flush_saw_stopped = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&flush_saw_stopped);
    let gate_ref = gate.clone();

    let report = gate.confirm_stop_with_flush(stop_ts, move |r| {
        assert!(gate_ref.stop_confirmed_at_ms().is_some());
        assert_eq!(r.stop_confirmed_at_ms, stop_ts);
        flag_clone.store(true, Ordering::Release);
    });

    assert!(flush_saw_stopped.load(Ordering::Acquire));
    assert!(report.storage_flush_invoked_after_close);
    assert_eq!(report.revoked_generation, 1);
    assert_eq!(report.new_generation, 2);
    assert!(tok_queued.is_cancelled());
    assert!(h_post.cancel_token.is_cancelled());
    assert!(h_pre.cancel_token.is_cancelled());
    assert!(h_mid.cancel_token.is_cancelled());

    // All 4 in-flight requests must be enumerated individually with their exact stages.
    let by_id: BTreeMap<_, _> = report
        .in_flight
        .iter()
        .map(|s| (s.permit_id.as_str(), s.stage))
        .collect();
    assert_eq!(by_id.get("st-queued"), Some(&EgressStage::Queued));
    assert_eq!(
        by_id.get("st-post-reserve"),
        Some(&EgressStage::PostReserve)
    );
    assert_eq!(by_id.get("st-pre-send"), Some(&EgressStage::PreSend));
    assert_eq!(by_id.get("st-mid-stream"), Some(&EgressStage::MidStream));
    assert_eq!(report.in_flight.len(), 4);

    // Post-reserve and pre-send handoffs MUST fail with Stopped.
    assert!(matches!(
        gate.authorize_send_handoff("st-post-reserve", 1, stop_ts + 5),
        Err(EgressError::Stopped { .. })
    ));
    assert!(matches!(
        gate.authorize_send_handoff("st-pre-send", 1, stop_ts + 5),
        Err(EgressError::Stopped { .. })
    ));

    // Any new HTTP request after confirm_stop MUST NOT reach the endpoint.
    let p_after = permit(
        "st-after-stop",
        "t1",
        1,
        "proj-stop",
        "m1",
        CostTier::FreePool,
        500,
        now,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.execute_http_request(
            Some(p_after),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            stop_ts + 10,
        )
        .await,
        Err(EgressError::Stopped { .. })
    ));
    assert!(endpoint.requests_received_after(stop_ts).is_empty());
    assert_eq!(endpoint.request_count(), 0);

    // Even after resume with a strictly newer generation, old generation 1 stays non-replayable.
    gate.resume_after_stop(3).expect("resume gen 3");
    let old_gen_p = permit(
        "st-old-gen",
        "t1",
        1,
        "proj-stop",
        "m1",
        CostTier::FreePool,
        500,
        now,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.reserve(
            Some(old_gen_p),
            &authority,
            TrafficClass::Foreground,
            stop_ts + 20
        ),
        Err(EgressError::StaleGeneration {
            permit_generation: 1,
            current_generation: 3,
            ..
        })
    ));

    endpoint.shutdown();
}

/// Free-vs-paid credential isolation:
/// Simulated paid credential visible in HostCredentialVault is unreachable by FreePool sender,
/// zero paid headers appear on the wire, caller-injected paid/auth headers are rejected, and
/// paid route request count stays 0 even when free pool is exhausted.
#[tokio::test]
async fn free_vs_paid_credential_isolation_and_zero_paid_route_on_exhaustion() {
    let paid_secret = "paid-host-only-credential-sentinel-99999";
    let vault = HostCredentialVault::new(
        Some(PaidCredentials::new(paid_secret)),
        FreePoolCredentials::with_free_token("free-pool-scoped-token"),
    );
    assert!(vault.has_paid_credential());
    // Ensure Debug output redacts secrets.
    assert!(!format!("{vault:?}").contains(paid_secret));
    assert!(!format!("{vault:?}").contains("free-pool-scoped-token"));

    let endpoint = CountableFakeEndpoint::start(|_| FakeResponseSpec::ok_usage(500)).await;
    let authority = endpoint.authority();
    let cfg = base_config("proj-iso", &[&authority], 600, 5);
    let gate = ControlledEgressGate::new(cfg, vault.free_pool_credentials()).expect("gate");
    let t0 = now_unix_ms();

    // 1. Authorized free call succeeds with free token and ZERO paid credential headers.
    let p1 = permit(
        "iso-1",
        "t-iso",
        1,
        "proj-iso",
        "free-m",
        CostTier::FreePool,
        500,
        t0,
        RequestPurpose::Foreground,
    );
    let resp = gate
        .execute_http_request(
            Some(p1),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            t0,
        )
        .await
        .expect("free request ok");
    assert_eq!(resp.status, 200);
    assert_eq!(
        endpoint.count_requests_with_header_value_containing(paid_secret),
        0
    );
    assert_eq!(endpoint.count_requests_with_header("x-paid-credential"), 0);
    assert_eq!(endpoint.count_requests_with_header("x-axon-paid-key"), 0);
    assert_eq!(gate.paid_route_request_count(), 0);
    assert_eq!(gate.free_route_request_count(), 1);

    // 2. Caller attempting to inject Authorization or paid header into FreePool is rejected.
    let p_inj = permit(
        "iso-inj",
        "t-iso",
        1,
        "proj-iso",
        "free-m",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Foreground,
    );
    let mut bad_headers = BTreeMap::new();
    bad_headers.insert("Authorization".to_string(), format!("Bearer {paid_secret}"));
    let err = gate
        .execute_http_request(
            Some(p_inj),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            bad_headers,
            t0 + 1,
        )
        .await
        .expect_err("injected auth header must be rejected");
    assert!(matches!(
        err,
        EgressError::CredentialIsolationViolation { .. }
    ));
    assert_eq!(
        endpoint.count_requests_with_header_value_containing(paid_secret),
        0
    );

    // 3. Exhaust free quota; paid request MUST be rejected and paid route count stays 0.
    let p_exhaust = permit(
        "iso-exhaust",
        "t-iso",
        1,
        "proj-iso",
        "free-m",
        CostTier::FreePool,
        200,
        t0,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.execute_http_request(
            Some(p_exhaust),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            t0 + 2,
        )
        .await,
        Err(EgressError::InsufficientQuota { .. })
    ));

    let p_paid = permit(
        "iso-paid-fallback",
        "t-iso",
        1,
        "proj-iso",
        "paid-m",
        CostTier::Paid,
        100,
        t0,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.execute_http_request(
            Some(p_paid),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            t0 + 3,
        )
        .await,
        Err(EgressError::PaidRouteDisabled)
    ));
    assert_eq!(gate.paid_route_request_count(), 0);
    assert_eq!(endpoint.request_count(), 1);
    assert_eq!(
        endpoint.count_requests_with_header_value_containing(paid_secret),
        0
    );

    endpoint.shutdown();
}

/// Concurrent race for last token / last call: at most 1 winner across many tokio tasks.
/// New child subtask and simulated restart NEVER reset global rolling quota.
#[tokio::test]
async fn concurrent_last_token_and_last_call_race_plus_restart_conservation() {
    let mut cfg = base_config("proj-race", &["race.local:8080"], 1_000, 1);
    cfg.cooldown.max_concurrency_per_domain = 16;
    let gate = Arc::new(
        ControlledEgressGate::new(cfg.clone(), FreePoolCredentials::anonymous()).expect("gate"),
    );
    gate.register_root_task(
        "root-race",
        QuotaLimits {
            max_tokens: 1_000,
            max_calls: 1,
        },
    );
    gate.register_child_task("child-race", "root-race");

    let mut handles = Vec::new();
    for i in 0..16 {
        let g = Arc::clone(&gate);
        handles.push(tokio::spawn(async move {
            let task = if i % 2 == 0 {
                "root-race"
            } else {
                "child-race"
            };
            let p = permit(
                &format!("race-{i}"),
                task,
                1,
                "proj-race",
                "free-m",
                CostTier::FreePool,
                1_000,
                10_000,
                RequestPurpose::Execution,
            );
            g.reserve(Some(p), "race.local:8080", TrafficClass::Foreground, 10_000)
        }));
    }

    let mut winners = 0;
    for h in handles {
        if h.await.expect("join").is_ok() {
            winners += 1;
        }
    }
    assert_eq!(
        winners, 1,
        "at most 1 concurrent racer may win the last call/token"
    );

    // Simulate restart: quota stays exhausted, new task/subtask cannot reset rolling quota.
    let snap = gate.export_snapshot();
    let restarted =
        ControlledEgressGate::from_snapshot(cfg, FreePoolCredentials::anonymous(), snap)
            .expect("restart");
    restarted.register_root_task(
        "root-new-task",
        QuotaLimits {
            max_tokens: 1_000,
            max_calls: 10,
        },
    );
    let p_new = permit(
        "after-restart",
        "root-new-task",
        1,
        "proj-race",
        "free-m",
        CostTier::FreePool,
        1,
        10_001,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        restarted.reserve(
            Some(p_new),
            "race.local:8080",
            TrafficClass::Foreground,
            10_001
        ),
        Err(EgressError::InsufficientCallQuota { .. })
    ));
}

/// Deterministic rejections for missing, duplicate, expired, stale-generation, unauthorized
/// destination, and model-lock violation.
#[test]
fn deterministic_permit_and_policy_rejections() {
    let mut cfg = base_config("proj-auth", &["ok.local:8000"], 10_000, 10);
    cfg.project_model_policies.insert(
        "proj-auth".to_string(),
        ModelLockPolicy::Locked("locked-model-v1".to_string()),
    );
    let gate = ControlledEgressGate::new(cfg, FreePoolCredentials::anonymous()).expect("gate");
    let t0 = 50_000;

    // Missing permit
    assert!(matches!(
        gate.reserve(None, "ok.local:8000", TrafficClass::Foreground, t0),
        Err(EgressError::MissingPermit)
    ));

    // Expired permit
    let mut p_exp = permit(
        "p-exp",
        "t1",
        1,
        "proj-auth",
        "locked-model-v1",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Foreground,
    );
    p_exp.expires_at_ms = t0 + 50;
    assert!(matches!(
        gate.reserve(
            Some(p_exp),
            "ok.local:8000",
            TrafficClass::Foreground,
            t0 + 50
        ),
        Err(EgressError::ExpiredPermit { .. })
    ));

    // Stale generation
    let p_stale = permit(
        "p-stale",
        "t1",
        99,
        "proj-auth",
        "locked-model-v1",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.reserve(Some(p_stale), "ok.local:8000", TrafficClass::Foreground, t0),
        Err(EgressError::StaleGeneration { .. })
    ));

    // Unauthorized destination
    let p_unauth = permit(
        "p-unauth",
        "t1",
        1,
        "proj-auth",
        "locked-model-v1",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.reserve(
            Some(p_unauth),
            "evil.local:9999",
            TrafficClass::Foreground,
            t0
        ),
        Err(EgressError::UnauthorizedDestination { .. })
    ));

    // Model lock violation
    let p_model = permit(
        "p-wrong-model",
        "t1",
        1,
        "proj-auth",
        "other-model",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.reserve(Some(p_model), "ok.local:8000", TrafficClass::Foreground, t0),
        Err(EgressError::ModelLockViolation { .. })
    ));

    // Valid reserve succeeds once; reusing same permit_id fails deterministically.
    let p_ok = permit(
        "p-dup",
        "t1",
        1,
        "proj-auth",
        "locked-model-v1",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Foreground,
    );
    let _ = gate
        .reserve(
            Some(p_ok.clone()),
            "ok.local:8000",
            TrafficClass::Foreground,
            t0,
        )
        .expect("first reserve");
    gate.record_response_success("p-dup", 100, "r-dup", t0 + 1)
        .expect("settle");
    assert!(matches!(
        gate.reserve(
            Some(p_ok),
            "ok.local:8000",
            TrafficClass::Foreground,
            t0 + 2
        ),
        Err(EgressError::DuplicatePermit { .. })
    ));
}

/// U07: Locked model returning 429 gives foreground immediate error and background cooldown
/// respecting `Retry-After`, with zero silent model switch.
#[tokio::test]
async fn u07_locked_model_foreground_immediate_error_vs_background_retry_after_cooldown() {
    let endpoint =
        CountableFakeEndpoint::start_scripted(vec![FakeResponseSpec::rate_limited(17)]).await;
    let authority = endpoint.authority();
    let mut cfg = base_config("proj-u07", &[&authority], 50_000, 10);
    cfg.project_model_policies.insert(
        "proj-u07".to_string(),
        ModelLockPolicy::Locked("pinned-model".to_string()),
    );
    let gate = ControlledEgressGate::new(cfg, FreePoolCredentials::anonymous()).expect("gate");
    let t0 = 200_000;

    // Trigger 429 with Retry-After: 17 on foreground request.
    let p_fg = permit(
        "u07-fg-1",
        "t-fg",
        1,
        "proj-u07",
        "pinned-model",
        CostTier::FreePool,
        500,
        t0,
        RequestPurpose::Foreground,
    );
    let fg_err = gate
        .execute_http_request(
            Some(p_fg),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            t0,
        )
        .await
        .expect_err("429 on locked model must return immediate error");
    assert_eq!(
        fg_err,
        EgressError::LockedModelUnavailable {
            model_id: "pinned-model".to_string(),
            traffic_class: TrafficClass::Foreground,
            action: LockedModelAction::ImmediateError,
        }
    );

    // Background caller on same locked model during cooldown receives BackgroundCooldown
    // honoring exact Retry-After = 17_000 ms (never shortened!).
    let p_bg = permit(
        "u07-bg-1",
        "t-bg",
        1,
        "proj-u07",
        "pinned-model",
        CostTier::FreePool,
        500,
        t0,
        RequestPurpose::Background,
    );
    let bg_err = gate
        .reserve(Some(p_bg), &authority, TrafficClass::Background, t0 + 2_000)
        .expect_err("bg must wait respecting Retry-After");
    assert_eq!(
        bg_err,
        EgressError::LockedModelUnavailable {
            model_id: "pinned-model".to_string(),
            traffic_class: TrafficClass::Background,
            action: LockedModelAction::BackgroundCooldown {
                retry_until_ms: t0 + 17_000,
                retry_after_ms: 15_000,
            },
        }
    );

    // Attempting silent model switch still fails with ModelLockViolation.
    let p_switch = permit(
        "u07-switch",
        "t-fg",
        1,
        "proj-u07",
        "fallback-model",
        CostTier::FreePool,
        500,
        t0,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.reserve(
            Some(p_switch),
            &authority,
            TrafficClass::Foreground,
            t0 + 2_000
        ),
        Err(EgressError::ModelLockViolation { .. })
    ));

    assert_eq!(endpoint.request_count(), 1);
    endpoint.shutdown();
}

/// Domain cooldown on repeated 502s with half-open max 1 probe while sibling domain continues.
#[test]
fn domain_cooldown_half_open_single_probe_while_sibling_domain_continues() {
    let cfg = base_config(
        "proj-cd",
        &["bad.local:8000", "good.local:8000"],
        100_000,
        20,
    );
    let gate = ControlledEgressGate::new(cfg, FreePoolCredentials::anonymous()).expect("gate");
    let t0 = 300_000;

    // 3 consecutive 502s within 30s open bad.local:8000 for 60s.
    for i in 1..=3 {
        let p = permit(
            &format!("cd-502-{i}"),
            "t-cd",
            1,
            "proj-cd",
            "free-m",
            CostTier::FreePool,
            1_000,
            t0,
            RequestPurpose::Execution,
        );
        gate.reserve(
            Some(p),
            "bad.local:8000",
            TrafficClass::Foreground,
            t0 + i * 1_000,
        )
        .expect("reserve");
        gate.record_http_502_unknown(&format!("cd-502-{i}"), t0 + i * 1_000)
            .expect("502");
    }

    assert_eq!(
        gate.domain_health("bad.local:8000", t0 + 5_000),
        DomainHealthSnapshot::Open {
            retry_until_ms: t0 + 63_000,
            reason: CooldownReason::Consecutive502,
        }
    );

    // Sibling authorized domain continues completely unaffected.
    let p_sib = permit(
        "cd-sibling",
        "t-cd",
        1,
        "proj-cd",
        "free-m",
        CostTier::FreePool,
        1_000,
        t0,
        RequestPurpose::Foreground,
    );
    let _ = gate
        .reserve(
            Some(p_sib),
            "good.local:8000",
            TrafficClass::Foreground,
            t0 + 5_000,
        )
        .expect("sibling domain must proceed");
    gate.record_response_success("cd-sibling", 1_000, "r-sib", t0 + 5_100)
        .expect("settle sibling");

    // During cooldown window, bad.local rejects requests.
    let p_blocked = permit(
        "cd-blocked",
        "t-cd",
        1,
        "proj-cd",
        "free-m",
        CostTier::FreePool,
        1_000,
        t0,
        RequestPurpose::Foreground,
    );
    assert!(matches!(
        gate.reserve(
            Some(p_blocked),
            "bad.local:8000",
            TrafficClass::Foreground,
            t0 + 10_000
        ),
        Err(EgressError::DomainCoolingDown {
            half_open_busy: false,
            ..
        })
    ));

    // After cooldown expires, half-open allows EXACTLY ONE probe.
    let probe_ts = t0 + 63_000;
    let mut p_probe1 = permit(
        "cd-probe-1",
        "t-cd",
        1,
        "proj-cd",
        "free-m",
        CostTier::FreePool,
        1_000,
        probe_ts,
        RequestPurpose::Probe,
    );
    p_probe1.expires_at_ms = probe_ts + 30_000;
    let h_probe = gate
        .reserve(
            Some(p_probe1),
            "bad.local:8000",
            TrafficClass::Foreground,
            probe_ts,
        )
        .expect("first half-open probe allowed");
    assert!(h_probe.is_half_open_probe);

    // Concurrent 2nd request while probe is active is rejected with half_open_busy = true.
    let mut p_probe2 = permit(
        "cd-probe-2",
        "t-cd",
        1,
        "proj-cd",
        "free-m",
        CostTier::FreePool,
        1_000,
        probe_ts,
        RequestPurpose::Probe,
    );
    p_probe2.expires_at_ms = probe_ts + 30_000;
    assert!(matches!(
        gate.reserve(
            Some(p_probe2),
            "bad.local:8000",
            TrafficClass::Foreground,
            probe_ts + 100
        ),
        Err(EgressError::DomainCoolingDown {
            half_open_busy: true,
            ..
        })
    ));

    // Successful probe closes circuit.
    gate.record_response_success("cd-probe-1", 500, "r-probe-1", probe_ts + 200)
        .expect("probe success");
    assert_eq!(
        gate.domain_health("bad.local:8000", probe_ts + 300),
        DomainHealthSnapshot::Closed
    );
}

/// L07: CountableFakeEndpoint detects unexpected extra planning/routing calls.
#[tokio::test]
async fn l07_detects_extra_planning_calls_on_countable_fake_endpoint() {
    let endpoint = CountableFakeEndpoint::start(|_| FakeResponseSpec::ok_usage(100)).await;
    let authority = endpoint.authority();
    let cfg = base_config("proj-l07", &[&authority], 50_000, 10);
    let gate = ControlledEgressGate::new(cfg, FreePoolCredentials::anonymous()).expect("gate");
    let t0 = now_unix_ms();

    // Expected: 1 execution call, 0 planning calls. Inject 1 unexpected planning call.
    let p_exec = permit(
        "l07-exec",
        "t-l07",
        1,
        "proj-l07",
        "free-m",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Execution,
    );
    let p_extra_plan = permit(
        "l07-extra-plan",
        "t-l07",
        1,
        "proj-l07",
        "free-m",
        CostTier::FreePool,
        100,
        t0,
        RequestPurpose::Planning,
    );
    let _ = gate
        .execute_http_request(
            Some(p_exec),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            t0,
        )
        .await
        .expect("exec ok");
    let _ = gate
        .execute_http_request(
            Some(p_extra_plan),
            endpoint.url(),
            TrafficClass::Foreground,
            b"{}".to_vec(),
            BTreeMap::new(),
            t0 + 1,
        )
        .await
        .expect("injected planning call recorded");

    assert_eq!(endpoint.request_count(), 2);
    assert_eq!(endpoint.count_requests_by_purpose("execution"), 1);
    assert_eq!(endpoint.count_requests_by_purpose("planning"), 1);

    let extra = endpoint.detect_extra_planning_calls(0);
    assert_eq!(extra.len(), 1);
    assert_eq!(extra[0].permit_id.as_deref(), Some("l07-extra-plan"));
    assert_eq!(extra[0].purpose.as_deref(), Some("planning"));

    // Verify clean timing record exists (nonzero timestamp).
    assert!(extra[0].received_at_ms > 0);
    // Small brief pause not needed; ensure shutdown runs cleanly.
    tokio::time::sleep(Duration::from_millis(5)).await;
    endpoint.shutdown();
}
