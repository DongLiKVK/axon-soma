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
    JsonlTraceSink, MemoryTraceSink, ObservabilityError, TraceEventKind, TraceLevel, TraceRecord,
    TraceSink,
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
