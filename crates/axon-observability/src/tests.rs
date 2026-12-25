use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;

use axon_protocol::{
    ExecDecision, ProbeObservation, ProviderUsageReceipt, SessionMode, UsageProvenance,
};
use serde_json::json;
use tempfile::tempdir;
use uuid::Uuid;

use crate::{
    CutUsagePair, CutUsageTracker, JsonlSpineDecisionsLog, JsonlTraceSink, MemoryTraceSink,
    ObservabilityError, SpineDecisionKind, SpineDecisionRecord, TraceEventKind, TraceLevel,
    TraceRecord, TraceSink,
};

fn sample_events() -> Vec<(TraceLevel, u64, TraceEventKind)> {
    vec![
        (
            TraceLevel::Info,
            1_000,
            TraceEventKind::PromptCompiled {
                plan_id: Uuid::nil(),
                session_mode: SessionMode::ColdStart,
                prefix_sha256: "abc123".to_string(),
                prefix_bytes: 4096,
                compile_duration_us: 320,
                reused: false,
            },
        ),
        (
            TraceLevel::Info,
            1_050,
            TraceEventKind::LatencyMeasured {
                operation: "gateway.complete".to_string(),
                duration_ms: 120,
                ok: true,
                detail: None,
            },
        ),
        (
            TraceLevel::Warn,
            1_100,
            TraceEventKind::PolicyEvaluated {
                tool_name: "read_file".to_string(),
                decision: ExecDecision::Allow {
                    reason: "read-only workspace tool".to_string(),
                },
            },
        ),
        (
            TraceLevel::Debug,
            1_200,
            TraceEventKind::CompactionExecuted {
                turn_index: 4,
                segments_before: 18,
                segments_after: 7,
                prefix_preserved: true,
            },
        ),
        (
            TraceLevel::Info,
            1_300,
            TraceEventKind::Custom {
                name: "checkpoint".to_string(),
                fields: BTreeMap::from([("b".to_string(), json!(2)), ("a".to_string(), json!(1))]),
            },
        ),
    ]
}

#[test]
fn prefill_heartbeat_defaults_label_and_serde_roundtrip() {
    assert_eq!(crate::DEFAULT_PREFILL_HEARTBEAT_THRESHOLD_SECS, 10);
    let heartbeat = crate::PrefillHeartbeat {
        turn_index: 3,
        elapsed_secs: 12,
        estimated_context_tokens: 4500,
    };
    assert_eq!(heartbeat.status_label(), "Thinking... 12s · ~4500 tokens");
    let encoded = serde_json::to_string(&heartbeat).expect("serialize heartbeat");
    let decoded: crate::PrefillHeartbeat = serde_json::from_str(&encoded).expect("read heartbeat");
    assert_eq!(decoded, heartbeat);
}

#[test]
fn prefill_heartbeat_trace_roundtrip_and_rollout_audit() {
    let record = TraceRecord::new(
        0,
        "sess-prefill",
        12_000,
        TraceLevel::Info,
        TraceEventKind::PrefillHeartbeat {
            turn_index: 3,
            elapsed_secs: 12,
            estimated_context_tokens: 4500,
        },
    )
    .expect("create heartbeat record");
    let encoded = serde_json::to_value(&record).expect("serialize record");
    assert_eq!(encoded["event"]["type"], "prefill_heartbeat");
    let decoded: TraceRecord = serde_json::from_value(encoded).expect("read record");
    assert_eq!(decoded, record);
    decoded.verify_digest().expect("verify heartbeat digest");

    let export = crate::RolloutAuditExport::from_records("sess-prefill", &[decoded])
        .expect("export heartbeat");
    assert_eq!(export.record_count, 1);
    assert!(export.latency_summaries.is_empty());
    assert!(export.capability_observations.is_empty());
    assert_eq!(
        export.provenance_audit,
        crate::ProvenanceAuditSummary::default()
    );
}

#[test]
fn jsonl_roundtrip_and_replay_append() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("session.jsonl");
    let mut sink = JsonlTraceSink::create_new(&path, "sess-roundtrip").expect("create sink");
    assert_eq!(sink.path(), path.as_path());

    for (level, ts, event) in sample_events() {
        sink.emit(level, ts, event).expect("emit");
    }
    let original_records = sink.records().to_vec();
    drop(sink);

    let mut replayed = JsonlTraceSink::open_replay(&path).expect("replay");
    assert_eq!(replayed.session_id(), "sess-roundtrip");
    assert_eq!(replayed.records(), original_records.as_slice());

    let appended = replayed
        .emit(
            TraceLevel::Info,
            1_400,
            TraceEventKind::LatencyMeasured {
                operation: "gateway.complete".to_string(),
                duration_ms: 85,
                ok: true,
                detail: Some("post-replay".to_string()),
            },
        )
        .expect("append after replay");
    assert_eq!(appended.seq, original_records.len() as u64);
    assert!(appended.verify_digest().is_ok());
}

#[test]
fn tampered_jsonl_record_rejected_with_digest_mismatch() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("tampered.jsonl");
    let mut sink = JsonlTraceSink::create_new(&path, "sess-tamper").expect("create sink");
    sink.emit(
        TraceLevel::Info,
        2_000,
        TraceEventKind::LatencyMeasured {
            operation: "plan.compile".to_string(),
            duration_ms: 42,
            ok: true,
            detail: None,
        },
    )
    .expect("emit");
    drop(sink);

    let content = fs::read_to_string(&path).expect("read");
    let tampered = content.replace("42", "999");
    fs::write(&path, tampered).expect("write tampered");

    let err = JsonlTraceSink::open_replay(&path).expect_err("must reject tampered record");
    assert!(matches!(
        err,
        ObservabilityError::DigestMismatch { seq: 0, .. }
    ));
}

#[test]
fn truncated_tail_line_rejected_with_offset() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("truncated.jsonl");
    let mut sink = JsonlTraceSink::create_new(&path, "sess-trunc").expect("create sink");
    sink.emit(
        TraceLevel::Info,
        3_000,
        TraceEventKind::LatencyMeasured {
            operation: "cache.lookup".to_string(),
            duration_ms: 5,
            ok: true,
            detail: None,
        },
    )
    .expect("emit");
    drop(sink);

    let valid_len = fs::metadata(&path).expect("metadata").len();
    let mut f = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open append");
    f.write_all(br#"{"seq":1,"session_id":"sess-trunc""#)
        .expect("write partial");
    drop(f);

    let err = JsonlTraceSink::open_replay(&path).expect_err("must reject truncated tail");
    assert_eq!(
        err,
        ObservabilityError::TruncatedTailLine {
            line_number: 2,
            byte_offset: valid_len,
        }
    );
}

#[test]
fn corrupted_json_line_rejected() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("corrupt.jsonl");
    fs::write(&path, "not-valid-json\n").expect("write");

    let err = JsonlTraceSink::open_replay(&path).expect_err("must reject corrupted line");
    assert!(matches!(
        err,
        ObservabilityError::CorruptedRecord { line_number: 1, .. }
    ));
}

#[test]
fn latency_percentiles_and_ok_error_counts() {
    let mut sink = MemoryTraceSink::new("sess-latency").expect("memory sink");
    for (idx, (dur, ok)) in [
        (50, true),
        (10, true),
        (30, false),
        (20, true),
        (40, true),
        (100, false),
        (60, true),
        (70, true),
        (80, true),
        (90, true),
    ]
    .into_iter()
    .enumerate()
    {
        sink.emit(
            TraceLevel::Info,
            idx as u64,
            TraceEventKind::LatencyMeasured {
                operation: "op.beta".to_string(),
                duration_ms: dur,
                ok,
                detail: None,
            },
        )
        .expect("emit");
    }
    sink.emit(
        TraceLevel::Info,
        99,
        TraceEventKind::LatencyMeasured {
            operation: "op.alpha".to_string(),
            duration_ms: 15,
            ok: true,
            detail: None,
        },
    )
    .expect("emit");

    let export = sink.export_rollout_audit().expect("export");
    assert_eq!(export.latency_summaries.len(), 2);
    assert_eq!(export.latency_summaries[0].operation, "op.alpha");
    assert_eq!(export.latency_summaries[0].p50_ms, 15);
    assert_eq!(export.latency_summaries[0].p95_ms, 15);

    let beta = &export.latency_summaries[1];
    assert_eq!(beta.operation, "op.beta");
    assert_eq!(beta.count, 10);
    assert_eq!(beta.ok_count, 8);
    assert_eq!(beta.error_count, 2);
    assert_eq!(beta.min_ms, 10);
    assert_eq!(beta.p50_ms, 50);
    assert_eq!(beta.p95_ms, 100);
    assert_eq!(beta.max_ms, 100);
}

#[test]
fn usage_provenance_strict_bucket_separation_and_none_preservation() {
    let mut sink = MemoryTraceSink::new("sess-usage").expect("memory sink");
    let receipts = [
        ProviderUsageReceipt {
            total_input_tokens: Some(1_000),
            cached_input_tokens: Some(600),
            uncached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: Some(200),
            provenance: UsageProvenance::RealProviderReceipt,
            raw_source: Some("anthropic_messages_v1".to_string()),
        },
        ProviderUsageReceipt {
            total_input_tokens: Some(500),
            cached_input_tokens: None,
            uncached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: Some(50),
            provenance: UsageProvenance::RealProviderReceipt,
            raw_source: Some("openai_responses_v1".to_string()),
        },
        ProviderUsageReceipt {
            total_input_tokens: Some(9_999),
            cached_input_tokens: Some(9_000),
            uncached_input_tokens: Some(999),
            cache_creation_input_tokens: Some(100),
            output_tokens: Some(300),
            provenance: UsageProvenance::SimulatedMockServer,
            raw_source: Some("local_mock_server".to_string()),
        },
        ProviderUsageReceipt {
            total_input_tokens: Some(777),
            cached_input_tokens: None,
            uncached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: None,
            provenance: UsageProvenance::EstimatedUnavailable,
            raw_source: Some("estimated_fallback".to_string()),
        },
    ];

    for (idx, receipt) in receipts.into_iter().enumerate() {
        sink.emit(
            TraceLevel::Info,
            idx as u64,
            TraceEventKind::UsageObserved {
                provider_id: "p".to_string(),
                model_id: "m".to_string(),
                request_id: Uuid::nil(),
                receipt,
            },
        )
        .expect("emit");
    }

    let audit = sink
        .export_rollout_audit()
        .expect("export")
        .provenance_audit;
    assert_eq!(audit.real_provider.receipt_count, 2);
    assert_eq!(audit.real_provider.total_input_tokens, Some(1_500));
    assert_eq!(audit.real_provider.cached_input_tokens, Some(600));
    assert_eq!(audit.real_provider.uncached_input_tokens, None);
    assert_eq!(audit.real_provider.cache_creation_input_tokens, None);
    assert_eq!(audit.real_provider.output_tokens, Some(250));

    assert_eq!(audit.simulated_mock.receipt_count, 1);
    assert_eq!(audit.simulated_mock.total_input_tokens, Some(9_999));

    assert_eq!(audit.estimated_unavailable.receipt_count, 1);
    assert_eq!(audit.estimated_unavailable.total_input_tokens, Some(777));
    assert_eq!(audit.estimated_unavailable.output_tokens, None);
}

#[test]
fn spoofed_raw_source_on_real_provider_receipt_rejected() {
    for spoofed in ["Local_MOCK_Gateway", "simulated-replay", "EstimatedTokens"] {
        let mut sink = MemoryTraceSink::new("sess-spoof").expect("memory sink");
        sink.emit(
            TraceLevel::Warn,
            10,
            TraceEventKind::UsageObserved {
                provider_id: "p".to_string(),
                model_id: "m".to_string(),
                request_id: Uuid::nil(),
                receipt: ProviderUsageReceipt {
                    total_input_tokens: Some(100),
                    cached_input_tokens: None,
                    uncached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    output_tokens: Some(20),
                    provenance: UsageProvenance::RealProviderReceipt,
                    raw_source: Some(spoofed.to_string()),
                },
            },
        )
        .expect("emit");

        let err = sink
            .export_rollout_audit()
            .expect_err("must reject spoofed raw_source");
        assert!(matches!(
            err,
            ObservabilityError::ProvenanceAuditViolation { .. }
        ));
    }
}

#[test]
fn capability_probe_preserves_none_vs_some_false() {
    let mut sink = MemoryTraceSink::new("sess-probe").expect("memory sink");
    let unknown = ProbeObservation::unknown(
        "requires_request_affinity",
        UsageProvenance::EstimatedUnavailable,
    );
    let unsupported = ProbeObservation::bool_probe(
        "supports_cached_usage_receipt",
        false,
        UsageProvenance::RealProviderReceipt,
    );

    for (idx, obs) in [unknown.clone(), unsupported.clone()]
        .into_iter()
        .enumerate()
    {
        sink.emit(
            TraceLevel::Info,
            idx as u64,
            TraceEventKind::CapabilityProbed {
                provider_id: "p".to_string(),
                model_id: "m".to_string(),
                observation: obs,
            },
        )
        .expect("emit");
    }

    let export = sink.export_rollout_audit().expect("export");
    assert_eq!(export.capability_observations.len(), 2);
    assert!(export.capability_observations[0].is_unknown());
    assert_eq!(export.capability_observations[0].observed, None);
    assert!(export.capability_observations[1].is_verified_unsupported());
    assert_eq!(
        export.capability_observations[1].observed,
        Some(serde_json::Value::Bool(false))
    );
}

#[test]
fn memory_and_jsonl_sinks_produce_identical_export_sha256() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("parity.jsonl");
    let mut mem = MemoryTraceSink::new("sess-parity").expect("mem");
    let mut jsonl = JsonlTraceSink::create_new(&path, "sess-parity").expect("jsonl");

    for (level, ts, event) in sample_events() {
        mem.emit(level, ts, event.clone()).expect("mem emit");
        jsonl.emit(level, ts, event).expect("jsonl emit");
    }

    let mem_export = mem.export_rollout_audit().expect("mem export");
    let jsonl_export = jsonl.export_rollout_audit().expect("jsonl export");
    let replayed = JsonlTraceSink::open_replay(&path).expect("replay");
    let replay_export = replayed.export_rollout_audit().expect("replay export");

    assert_eq!(mem_export, jsonl_export);
    assert_eq!(mem_export.export_sha256, jsonl_export.export_sha256);
    assert_eq!(mem_export.export_sha256, replay_export.export_sha256);
    assert_eq!(mem_export.export_sha256.len(), 64);

    // Direct record validation sanity check
    let rec = TraceRecord::new(
        0,
        "sess-parity",
        1,
        TraceLevel::Info,
        TraceEventKind::Custom {
            name: "ping".to_string(),
            fields: BTreeMap::new(),
        },
    )
    .expect("record");
    assert!(rec.verify_digest().is_ok());
}

#[test]
fn jsonl_spine_decisions_log_round_trip() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("nested").join("spine-decisions.jsonl");

    let mut log = JsonlSpineDecisionsLog::open_or_create(&path, "sess-spine").expect("create log");
    assert_eq!(log.path(), path.as_path());
    assert_eq!(log.session_id(), "sess-spine");
    assert!(log.records().is_empty());

    let first = log
        .append(SpineDecisionRecord {
            seq: 0,
            session_id: "sess-spine".to_string(),
            timestamp_ms: 10_000,
            turn_index: 3,
            kind: SpineDecisionKind::IngressOffload,
            estimated_tokens_before: 12_000,
            estimated_tokens_after: 8_500,
            estimated_saved_tokens: 3_500,
            estimated_rewrite_tokens: 0,
            shadow_ref: Some("shadow://blob-01".to_string()),
            reason: "offloaded large tool output".to_string(),
        })
        .expect("append first decision");
    assert_eq!(first.seq, 0);

    let second = log
        .append(SpineDecisionRecord {
            seq: 0,
            session_id: String::new(),
            timestamp_ms: 10_500,
            turn_index: 5,
            kind: SpineDecisionKind::LocalCut,
            estimated_tokens_before: 18_000,
            estimated_tokens_after: 13_000,
            estimated_saved_tokens: 5_000,
            estimated_rewrite_tokens: 1_200,
            shadow_ref: None,
            reason: "cut stale tool span".to_string(),
        })
        .expect("append second decision");
    assert_eq!(second.seq, 1);
    assert_eq!(second.session_id, "sess-spine");

    let snapshot = log.records().to_vec();
    drop(log);

    let mut reopened =
        JsonlSpineDecisionsLog::open_or_create(&path, "sess-spine").expect("reopen log");
    assert_eq!(reopened.records(), snapshot.as_slice());

    let third = reopened
        .append(SpineDecisionRecord {
            seq: 0,
            session_id: "sess-spine".to_string(),
            timestamp_ms: 11_000,
            turn_index: 6,
            kind: SpineDecisionKind::StageFold,
            estimated_tokens_before: 15_000,
            estimated_tokens_after: 9_000,
            estimated_saved_tokens: 6_000,
            estimated_rewrite_tokens: 800,
            shadow_ref: Some("fold-001".to_string()),
            reason: "folded completed stage".to_string(),
        })
        .expect("append after reopen");
    assert_eq!(third.seq, 2);
    assert_eq!(reopened.records().len(), 3);
}

#[test]
fn cut_usage_tracker_provenance_isolation_pairing_hit_rate_and_payback() {
    let mut tracker = CutUsageTracker::new();

    // Non-real receipts must be strictly excluded and counted.
    tracker.observe_receipt(&ProviderUsageReceipt {
        total_input_tokens: Some(9_999),
        cached_input_tokens: Some(9_000),
        uncached_input_tokens: Some(999),
        cache_creation_input_tokens: None,
        output_tokens: Some(500),
        provenance: UsageProvenance::SimulatedMockServer,
        raw_source: Some("mock_server".to_string()),
    });
    tracker.observe_receipt(&ProviderUsageReceipt {
        total_input_tokens: Some(4_444),
        cached_input_tokens: Some(1_000),
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: Some(200),
        provenance: UsageProvenance::EstimatedUnavailable,
        raw_source: Some("heuristic".to_string()),
    });

    let initial_summary = tracker.summary();
    assert_eq!(initial_summary.real_receipt_count, 0);
    assert_eq!(initial_summary.excluded_non_real_receipt_count, 2);
    assert_eq!(initial_summary.total_real_input_tokens, 0);
    assert_eq!(initial_summary.weighted_cache_hit_rate_pct, None);
    assert!(tracker.pairs().is_empty());

    // Turn 1: Real pre-cut receipt (10,000 input, 6,000 cached, 200 output).
    tracker.observe_receipt(&ProviderUsageReceipt {
        total_input_tokens: Some(10_000),
        cached_input_tokens: Some(6_000),
        uncached_input_tokens: Some(4_000),
        cache_creation_input_tokens: None,
        output_tokens: Some(200),
        provenance: UsageProvenance::RealProviderReceipt,
        raw_source: Some("openai_responses_v1".to_string()),
    });

    // Cut 1: Payback achieved (observed drop 3,000 >= rewrite penalty 1,000).
    tracker.record_cut_event("cut-1", 2, 3_200, 1_000);

    // Intervening non-real receipt must NOT consume the pending cut.
    tracker.observe_receipt(&ProviderUsageReceipt {
        total_input_tokens: Some(1_000),
        cached_input_tokens: Some(0),
        uncached_input_tokens: Some(1_000),
        cache_creation_input_tokens: None,
        output_tokens: Some(10),
        provenance: UsageProvenance::SimulatedMockServer,
        raw_source: Some("local_mock".to_string()),
    });
    assert!(tracker.pairs().is_empty());

    // Turn 2: Real post-cut receipt (7,000 input, 5,000 cached, 300 output).
    tracker.observe_receipt(&ProviderUsageReceipt {
        total_input_tokens: Some(7_000),
        cached_input_tokens: Some(5_000),
        uncached_input_tokens: Some(2_000),
        cache_creation_input_tokens: None,
        output_tokens: Some(300),
        provenance: UsageProvenance::RealProviderReceipt,
        raw_source: Some("openai_responses_v1".to_string()),
    });

    // Cut 2: Payback NOT achieved (observed drop 500 < rewrite penalty 1,500).
    tracker.record_cut_event("cut-2", 3, 1_000, 1_500);

    // Turn 3: Real post-cut receipt (6,500 input, 5,500 cached, 250 output).
    tracker.observe_receipt(&ProviderUsageReceipt {
        total_input_tokens: Some(6_500),
        cached_input_tokens: Some(5_500),
        uncached_input_tokens: Some(1_000),
        cache_creation_input_tokens: None,
        output_tokens: Some(250),
        provenance: UsageProvenance::RealProviderReceipt,
        raw_source: Some("openai_responses_v1".to_string()),
    });

    assert_eq!(
        tracker.pairs(),
        &[
            CutUsagePair {
                cut_id: "cut-1".to_string(),
                turn_index: 2,
                pre_input_tokens: 10_000,
                pre_cached_tokens: 6_000,
                post_input_tokens: 7_000,
                post_cached_tokens: 5_000,
                estimated_saved_tokens: 3_200,
                observed_input_delta: -3_000,
                rewrite_penalty_tokens: 1_000,
            },
            CutUsagePair {
                cut_id: "cut-2".to_string(),
                turn_index: 3,
                pre_input_tokens: 7_000,
                pre_cached_tokens: 5_000,
                post_input_tokens: 6_500,
                post_cached_tokens: 5_500,
                estimated_saved_tokens: 1_000,
                observed_input_delta: -500,
                rewrite_penalty_tokens: 1_500,
            },
        ]
    );

    let summary = tracker.summary();
    assert_eq!(summary.real_receipt_count, 3);
    assert_eq!(summary.excluded_non_real_receipt_count, 3);
    assert_eq!(summary.total_real_input_tokens, 23_500);
    assert_eq!(summary.total_real_cached_tokens, 16_500);
    assert_eq!(summary.total_real_output_tokens, 750);
    assert_eq!(summary.attributed_cut_batches, 2);
    // (3_200 - 1_000) + (1_000 - 1_500) = 2_200 - 500 = 1_700
    assert_eq!(summary.estimated_net_saved_tokens, 1_700);
    assert_eq!(summary.payback_achieved_count, 1);

    let hit_rate = summary
        .weighted_cache_hit_rate_pct
        .expect("weighted hit rate present");
    let expected_hit_rate = (16_500_f64 / 23_500_f64) * 100.0;
    assert!((hit_rate - expected_hit_rate).abs() < 1e-9);
}

#[test]
fn call_usage_recorded_trace_roundtrip_and_jsonl_replay() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("call-usage.jsonl");
    let mut sink = JsonlTraceSink::create_new(&path, "sess-call-usage").expect("create sink");

    let event = TraceEventKind::CallUsageRecorded {
        call_id: "call-001".to_string(),
        turn_index: 2,
        round_index: 1,
        purpose: "tool_round".to_string(),
        provider_id: "openai".to_string(),
        model_id: "gpt-5".to_string(),
        api_format: "openai_responses".to_string(),
        input_tokens: Some(1_200),
        cached_input_tokens: Some(800),
        cache_creation_tokens: None,
        output_tokens: Some(150),
        reasoning_tokens: Some(40),
        latency_ms: 412,
        provenance: UsageProvenance::RealProviderReceipt,
        estimated_cost_usd: Some(0.0125),
    };

    let emitted = sink
        .emit(TraceLevel::Info, 50_000, event.clone())
        .expect("emit call usage");
    emitted.verify_digest().expect("verify digest");

    let encoded = serde_json::to_value(&emitted).expect("serialize record");
    assert_eq!(encoded["event"]["type"], "call_usage_recorded");
    assert_eq!(encoded["event"]["call_id"], "call-001");
    assert!(encoded["event"].get("cache_creation_tokens").is_none());

    let decoded: TraceRecord = serde_json::from_value(encoded).expect("deserialize record");
    assert_eq!(decoded, emitted);
    drop(sink);

    let replayed = JsonlTraceSink::open_replay(&path).expect("replay jsonl");
    assert_eq!(replayed.records().len(), 1);
    assert_eq!(replayed.records()[0], emitted);
}

#[test]
fn call_usage_recorded_audit_export_enforces_provenance_honesty() {
    let mut sink = MemoryTraceSink::new("sess-call-audit").expect("memory sink");

    sink.emit(
        TraceLevel::Info,
        1_000,
        TraceEventKind::CallUsageRecorded {
            call_id: "real-1".to_string(),
            turn_index: 0,
            round_index: 0,
            purpose: "turn".to_string(),
            provider_id: "anthropic".to_string(),
            model_id: "claude-sonnet".to_string(),
            api_format: "anthropic_messages".to_string(),
            input_tokens: Some(1_000),
            cached_input_tokens: Some(400),
            cache_creation_tokens: Some(100),
            output_tokens: Some(200),
            reasoning_tokens: None,
            latency_ms: 350,
            provenance: UsageProvenance::RealProviderReceipt,
            estimated_cost_usd: Some(0.02),
        },
    )
    .expect("emit real");

    sink.emit(
        TraceLevel::Info,
        2_000,
        TraceEventKind::CallUsageRecorded {
            call_id: "sim-1".to_string(),
            turn_index: 1,
            round_index: 0,
            purpose: "subagent".to_string(),
            provider_id: "mock".to_string(),
            model_id: "mock-model".to_string(),
            api_format: "openai_chat".to_string(),
            input_tokens: Some(9_000),
            cached_input_tokens: Some(8_500),
            cache_creation_tokens: None,
            output_tokens: Some(500),
            reasoning_tokens: Some(100),
            latency_ms: 5,
            provenance: UsageProvenance::SimulatedMockServer,
            estimated_cost_usd: Some(0.99),
        },
    )
    .expect("emit simulated");

    sink.emit(
        TraceLevel::Info,
        3_000,
        TraceEventKind::CallUsageRecorded {
            call_id: "est-1".to_string(),
            turn_index: 2,
            round_index: 0,
            purpose: "compaction_summary".to_string(),
            provider_id: "local".to_string(),
            model_id: "local-llm".to_string(),
            api_format: "openai_chat".to_string(),
            input_tokens: Some(600),
            cached_input_tokens: None,
            cache_creation_tokens: None,
            output_tokens: None,
            reasoning_tokens: None,
            latency_ms: 90,
            provenance: UsageProvenance::EstimatedUnavailable,
            estimated_cost_usd: None,
        },
    )
    .expect("emit estimated");

    let export = sink.export_rollout_audit().expect("export audit");
    assert_eq!(export.record_count, 3);

    let audit = &export.provenance_audit;
    assert_eq!(audit.real_provider.receipt_count, 1);
    assert_eq!(audit.real_provider.total_input_tokens, Some(1_000));
    assert_eq!(audit.real_provider.cached_input_tokens, Some(400));
    assert_eq!(audit.real_provider.cache_creation_input_tokens, Some(100));
    assert_eq!(audit.real_provider.output_tokens, Some(200));
    assert_eq!(audit.real_provider.uncached_input_tokens, None);

    assert_eq!(audit.simulated_mock.receipt_count, 1);
    assert_eq!(audit.simulated_mock.total_input_tokens, Some(9_000));
    assert_eq!(audit.simulated_mock.cached_input_tokens, Some(8_500));
    assert_eq!(audit.simulated_mock.output_tokens, Some(500));

    assert_eq!(audit.estimated_unavailable.receipt_count, 1);
    assert_eq!(audit.estimated_unavailable.total_input_tokens, Some(600));
    assert_eq!(audit.estimated_unavailable.cached_input_tokens, None);
    assert_eq!(audit.estimated_unavailable.output_tokens, None);
}
