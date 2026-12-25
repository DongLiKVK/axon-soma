use std::fs::{self, OpenOptions};
use std::io::Write;

use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, ProtocolVersion, SegmentKind, SessionMode, TrustTier,
    sha256_hex,
};
use tempfile::tempdir;

use super::*;

fn sample_segment(id: &str, text: &str) -> CanonicalSegment {
    CanonicalSegment::new(
        id,
        SegmentKind::UserMessage,
        TrustTier::User,
        true,
        text,
        Vec::new(),
    )
}

#[test]
fn mode_transitions_and_illegal_regressions() {
    assert_eq!(
        validate_mode_transition(SessionMode::ColdStart, SessionMode::WarmSession),
        Ok(SessionMode::WarmSession)
    );
    assert_eq!(
        validate_mode_transition(SessionMode::ColdStart, SessionMode::ResumedSession),
        Ok(SessionMode::ResumedSession)
    );
    assert_eq!(
        validate_mode_transition(SessionMode::ResumedSession, SessionMode::WarmSession),
        Ok(SessionMode::WarmSession)
    );
    assert_eq!(
        validate_mode_transition(SessionMode::WarmSession, SessionMode::WarmSession),
        Ok(SessionMode::WarmSession)
    );

    assert!(matches!(
        validate_mode_transition(SessionMode::WarmSession, SessionMode::ColdStart),
        Err(SessionError::InvalidModeTransition {
            from: SessionMode::WarmSession,
            to: SessionMode::ColdStart,
            ..
        })
    ));
    assert!(matches!(
        validate_mode_transition(SessionMode::ResumedSession, SessionMode::ColdStart),
        Err(SessionError::InvalidModeTransition {
            from: SessionMode::ResumedSession,
            to: SessionMode::ColdStart,
            ..
        })
    ));
    assert!(matches!(
        validate_mode_transition(SessionMode::WarmSession, SessionMode::ResumedSession),
        Err(SessionError::InvalidModeTransition {
            from: SessionMode::WarmSession,
            to: SessionMode::ResumedSession,
            ..
        })
    ));

    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("modes.jsonl");
    let mut ledger = SessionLedger::create_new(
        &path,
        "sess-modes",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        1_000,
    )
    .expect("create ledger");
    assert_eq!(ledger.mode(), SessionMode::ColdStart);

    let wm1 = ConfirmedWatermark {
        turn_index: 1,
        prefix_sha256: sha256_hex(b"mode-prefix-1"),
        confirmed_segment_count: 1,
    };
    ledger
        .append_event(1_010, RolloutEvent::WatermarkConfirmed { watermark: wm1 })
        .expect("confirm watermark");
    assert_eq!(ledger.mode(), SessionMode::WarmSession);

    let mut resumed = SessionLedger::open_replay(&path).expect("open replay");
    assert_eq!(resumed.mode(), SessionMode::ResumedSession);

    let wm2 = ConfirmedWatermark {
        turn_index: 2,
        prefix_sha256: sha256_hex(b"mode-prefix-2"),
        confirmed_segment_count: 2,
    };
    resumed
        .append_event(1_020, RolloutEvent::WatermarkConfirmed { watermark: wm2 })
        .expect("advance watermark after resume");
    assert_eq!(resumed.mode(), SessionMode::WarmSession);
}

#[test]
fn watermark_persistence_idempotent_duplicate_regression_and_conflict() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("watermarks.jsonl");
    let mut ledger = SessionLedger::create_new(
        &path,
        "sess-wm",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        2_000,
    )
    .expect("create ledger");

    ledger
        .append_event(
            2_010,
            RolloutEvent::TurnAppended {
                turn_index: 1,
                segments: vec![sample_segment("seg-1", "hello")],
            },
        )
        .expect("append turn 1");

    let wm1 = ConfirmedWatermark {
        turn_index: 1,
        prefix_sha256: sha256_hex(b"prefix-turn-1"),
        confirmed_segment_count: 1,
    };
    ledger
        .append_event(
            2_020,
            RolloutEvent::WatermarkConfirmed {
                watermark: wm1.clone(),
            },
        )
        .expect("confirm watermark 1");
    assert_eq!(ledger.confirmed_watermark(), Some(&wm1));
    assert_eq!(ledger.mode(), SessionMode::WarmSession);

    // Exact duplicate watermark is idempotent.
    ledger
        .append_event(
            2_030,
            RolloutEvent::WatermarkConfirmed {
                watermark: wm1.clone(),
            },
        )
        .expect("idempotent duplicate watermark");
    assert_eq!(ledger.confirmed_watermark(), Some(&wm1));

    let wm2 = ConfirmedWatermark {
        turn_index: 2,
        prefix_sha256: sha256_hex(b"prefix-turn-2"),
        confirmed_segment_count: 2,
    };
    ledger
        .append_event(
            2_040,
            RolloutEvent::WatermarkConfirmed {
                watermark: wm2.clone(),
            },
        )
        .expect("advance watermark to turn 2");
    assert_eq!(ledger.confirmed_watermark(), Some(&wm2));

    // Regression to an earlier turn must be rejected.
    let regression_err = ledger
        .append_event(2_050, RolloutEvent::WatermarkConfirmed { watermark: wm1 })
        .expect_err("must reject watermark regression");
    assert_eq!(
        regression_err,
        SessionError::WatermarkRegression {
            previous_turn: 2,
            attempted_turn: 1,
        }
    );

    // Same turn with a conflicting digest must be rejected.
    let conflicting_wm2 = ConfirmedWatermark {
        turn_index: 2,
        prefix_sha256: sha256_hex(b"prefix-turn-2-conflict"),
        confirmed_segment_count: 2,
    };
    let conflict_err = ledger
        .append_event(
            2_060,
            RolloutEvent::WatermarkConfirmed {
                watermark: conflicting_wm2,
            },
        )
        .expect_err("must reject conflicting watermark");
    assert_eq!(
        conflict_err,
        SessionError::WatermarkConflict { turn_index: 2 }
    );

    // Malformed digest must be rejected.
    let invalid_wm = ConfirmedWatermark {
        turn_index: 3,
        prefix_sha256: "not-a-valid-sha256".to_string(),
        confirmed_segment_count: 3,
    };
    let invalid_err = ledger
        .append_event(
            2_070,
            RolloutEvent::WatermarkConfirmed {
                watermark: invalid_wm,
            },
        )
        .expect_err("must reject invalid watermark digest");
    assert!(matches!(
        invalid_err,
        SessionError::InvalidWatermarkDigest(_)
    ));

    // Watermark state persists across replay.
    let replayed = SessionLedger::open_replay(&path).expect("replay ledger");
    assert_eq!(replayed.confirmed_watermark(), Some(&wm2));
    assert_eq!(replayed.mode(), SessionMode::ResumedSession);
    assert_eq!(replayed.snapshot().last_seq, 5);
}

#[test]
fn tail_partial_line_detection_and_safe_recovery() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("tail-recovery.jsonl");
    let mut ledger = SessionLedger::create_new(
        &path,
        "sess-tail",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        3_000,
    )
    .expect("create ledger");

    ledger
        .append_event(
            3_010,
            RolloutEvent::TurnAppended {
                turn_index: 1,
                segments: vec![sample_segment("seg-1", "durable turn")],
            },
        )
        .expect("append durable turn");

    let valid_len = fs::metadata(&path).expect("read metadata").len();
    let partial_tail = br#"{"seq":3,"session_id":"sess-tail","timestamp_ms":3020"#;
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open for partial append");
        file.write_all(partial_tail).expect("write partial line");
        file.sync_data().expect("sync partial line");
    }

    let err = SessionLedger::open_replay(&path).expect_err("must detect truncated tail line");
    assert_eq!(
        err,
        SessionError::TruncatedTailLine {
            line_number: 3,
            byte_offset: valid_len,
        }
    );

    let report = SessionLedger::recover_truncated_tail(&path).expect("recover truncated tail");
    assert_eq!(
        report,
        TailRecoveryReport {
            original_len_bytes: valid_len + partial_tail.len() as u64,
            truncated_to_bytes: valid_len,
            discarded_bytes: partial_tail.len() as u64,
            recovered_records: 2,
        }
    );

    let replayed = SessionLedger::open_replay(&path).expect("replay after recovery");
    assert_eq!(replayed.records().len(), 2);
    assert_eq!(replayed.snapshot().last_seq, 2);
}

#[test]
fn corrupted_json_and_tampered_digest_rejected() {
    let dir = tempdir().expect("create temp dir");

    // 1. Corrupted JSON line
    let bad_json_path = dir.path().join("corrupted-json.jsonl");
    SessionLedger::create_new(
        &bad_json_path,
        "sess-corrupt",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        4_000,
    )
    .expect("create ledger");
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&bad_json_path)
            .expect("open for corrupt append");
        file.write_all(b"{not-valid-json\n")
            .expect("write corrupt json");
        file.sync_data().expect("sync corrupt json");
    }

    let json_err = SessionLedger::open_replay(&bad_json_path).expect_err("must reject bad JSON");
    assert!(matches!(
        json_err,
        SessionError::CorruptedRecord { line_number: 2, .. }
    ));

    // 2. Tampered payload with mismatched SHA-256 digest
    let tampered_path = dir.path().join("tampered-digest.jsonl");
    let mut ledger = SessionLedger::create_new(
        &tampered_path,
        "sess-tamper",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        4_100,
    )
    .expect("create ledger");
    ledger
        .append_event(
            4_110,
            RolloutEvent::TurnAppended {
                turn_index: 1,
                segments: vec![sample_segment("seg-1", "original-payload")],
            },
        )
        .expect("append turn");

    let original_text = fs::read_to_string(&tampered_path).expect("read ledger");
    let tampered_text = original_text.replace("original-payload", "tampered-payload");
    assert_ne!(original_text, tampered_text);
    fs::write(&tampered_path, tampered_text).expect("write tampered ledger");

    let digest_err =
        SessionLedger::open_replay(&tampered_path).expect_err("must reject tampered digest");
    assert!(matches!(
        digest_err,
        SessionError::DigestMismatch { seq: 2, .. }
    ));
}

#[test]
fn replay_duplicate_idempotency_conflict_and_out_of_order() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("replay-rules.jsonl");
    let mut ledger = SessionLedger::create_new(
        &path,
        "sess-replay",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        5_000,
    )
    .expect("create ledger");

    let rec2 = ledger
        .append_event(
            5_010,
            RolloutEvent::TurnAppended {
                turn_index: 1,
                segments: vec![sample_segment("seg-1", "turn one")],
            },
        )
        .expect("append seq 2");

    let mut replayed = SessionLedger::open_replay(&path).expect("open replay");
    assert_eq!(replayed.snapshot().last_seq, 2);

    // Exact duplicate record is idempotent and returns Ok(false).
    assert_eq!(replayed.apply_replay_record(rec2), Ok(false));
    assert_eq!(replayed.snapshot().record_count, 2);

    // Conflicting duplicate at seq 2 must be rejected.
    let conflicting_rec2 = RolloutRecord::new(
        2,
        "sess-replay".to_string(),
        5_011,
        RolloutEvent::TurnAppended {
            turn_index: 1,
            segments: vec![sample_segment("seg-1", "conflicting turn one")],
        },
    )
    .expect("build conflicting record");
    assert_eq!(
        replayed.apply_replay_record(conflicting_rec2),
        Err(SessionError::ConflictingDuplicate { seq: 2 })
    );

    // seq == 0 is out of order.
    let zero_seq = RolloutRecord::new(
        0,
        "sess-replay".to_string(),
        5_012,
        RolloutEvent::TurnAppended {
            turn_index: 2,
            segments: vec![sample_segment("seg-0", "zero seq")],
        },
    )
    .expect("build seq 0 record");
    assert_eq!(
        replayed.apply_replay_record(zero_seq),
        Err(SessionError::SequenceOutOfOrder {
            expected: 3,
            actual: 0,
        })
    );

    // Skipping seq 3 (sending seq 4) is out of order.
    let skipped_seq = RolloutRecord::new(
        4,
        "sess-replay".to_string(),
        5_013,
        RolloutEvent::TurnAppended {
            turn_index: 2,
            segments: vec![sample_segment("seg-4", "skipped seq")],
        },
    )
    .expect("build seq 4 record");
    assert_eq!(
        replayed.apply_replay_record(skipped_seq),
        Err(SessionError::SequenceOutOfOrder {
            expected: 3,
            actual: 4,
        })
    );

    // Mismatched session ID must be rejected.
    let wrong_session = RolloutRecord::new(
        3,
        "sess-other".to_string(),
        5_014,
        RolloutEvent::TurnAppended {
            turn_index: 2,
            segments: vec![sample_segment("seg-3", "wrong session")],
        },
    )
    .expect("build wrong session record");
    assert_eq!(
        replayed.apply_replay_record(wrong_session),
        Err(SessionError::SessionIdMismatch {
            expected: "sess-replay".to_string(),
            actual: "sess-other".to_string(),
        })
    );

    // Valid next record (seq 3) applies cleanly.
    let rec3 = RolloutRecord::new(
        3,
        "sess-replay".to_string(),
        5_015,
        RolloutEvent::TurnAppended {
            turn_index: 2,
            segments: vec![sample_segment("seg-3", "turn two")],
        },
    )
    .expect("build seq 3 record");
    assert_eq!(replayed.apply_replay_record(rec3), Ok(true));
    assert_eq!(replayed.snapshot().last_seq, 3);
    assert_eq!(replayed.snapshot().record_count, 3);
}

#[test]
fn compaction_lifecycle_round_trips_for_every_terminal_status() {
    use CompactionTerminalStatus::*;

    for status in [Succeeded, CancelledByUser, TimedOut, PersistError, Failed] {
        let dir = tempdir().expect("create temp dir");
        let path = dir.path().join("compaction.jsonl");
        let mut ledger = SessionLedger::create_new(
            &path,
            "sess-compact",
            ProtocolVersion::CURRENT,
            "model-alpha",
            "provider-test",
            7_000,
        )
        .expect("create ledger");
        assert!(!ledger.has_open_compaction());
        let started = ledger
            .append_event(
                7_010,
                RolloutEvent::CompactionStarted {
                    compaction_id: "compact-1".into(),
                    turn_index: 4,
                    trigger_reason: "context limit".into(),
                },
            )
            .expect("start compaction");
        assert!(ledger.has_open_compaction());
        assert_eq!(ledger.active_compaction_id(), Some("compact-1"));

        ledger
            .append_compaction_closure(7_020, "other", 4, Failed, None, None)
            .expect("record unrelated closure");
        assert_eq!(ledger.active_compaction_id(), Some("compact-1"));
        let mut resumed = SessionLedger::open_replay(&path).expect("replay open compaction");
        assert!(resumed.has_open_compaction());
        assert_eq!(resumed.active_compaction_id(), Some("compact-1"));

        let fold_id = (status == Succeeded).then(|| "fold-1".to_string());
        let finished = resumed
            .append_compaction_closure(7_030, "compact-1", 4, status, fold_id.clone(), None)
            .expect("finish compaction");
        assert_eq!(
            finished.event,
            RolloutEvent::CompactionFinished {
                compaction_id: "compact-1".into(),
                turn_index: 4,
                status,
                fold_id,
                detail: None,
            }
        );
        assert!(!resumed.has_open_compaction());
        assert_eq!(resumed.active_compaction_id(), None);

        let mut replayed = SessionLedger::open_replay(&path).expect("replay closed compaction");
        assert!(!replayed.has_open_compaction());
        assert_eq!(replayed.apply_replay_record(started), Ok(false));
        assert_eq!(replayed.active_compaction_id(), None);
        assert_eq!(replayed.records(), resumed.records());
        assert_eq!(replayed.snapshot().last_seq, 4);
        for (index, record) in replayed.records().iter().enumerate() {
            assert_eq!(record.seq, index as u64 + 1);
            record.verify_digest().expect("valid record digest");
        }
    }
}

#[test]
fn context_folded_append_and_replay_round_trip() {
    let dir = tempdir().expect("create temp dir");
    let path = dir.path().join("context-folded.jsonl");
    let mut ledger = SessionLedger::create_new(
        &path,
        "sess-fold",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        6_000,
    )
    .expect("create ledger");

    ledger
        .append_event(
            6_010,
            RolloutEvent::TurnAppended {
                turn_index: 1,
                segments: vec![
                    sample_segment("seg-1", "first message"),
                    sample_segment("seg-2", "second message"),
                ],
            },
        )
        .expect("append turn 1");

    let summary_segment = CanonicalSegment::new(
        "seg-summary-1",
        SegmentKind::CompactedSummary,
        TrustTier::Agent,
        true,
        "folded summary of turns 1..=2",
        Vec::new(),
    );
    let fold_event = RolloutEvent::ContextFolded {
        turn_index: 2,
        fold_id: "fold-001".to_string(),
        replaced_segment_ids: vec!["seg-1".to_string(), "seg-2".to_string()],
        summary_segment: summary_segment.clone(),
    };

    let appended = ledger
        .append_event(6_020, fold_event.clone())
        .expect("append context folded event");
    assert_eq!(appended.seq, 3);
    assert_eq!(appended.event, fold_event);
    assert!(appended.verify_digest().is_ok());

    let replayed = SessionLedger::open_replay(&path).expect("replay ledger");
    assert_eq!(replayed.snapshot().last_seq, 3);
    assert_eq!(replayed.snapshot().record_count, 3);
    assert_eq!(replayed.records()[2], appended);
    match &replayed.records()[2].event {
        RolloutEvent::ContextFolded {
            turn_index,
            fold_id,
            replaced_segment_ids,
            summary_segment: replayed_summary,
        } => {
            assert_eq!(*turn_index, 2);
            assert_eq!(fold_id, "fold-001");
            assert_eq!(
                replaced_segment_ids,
                &vec!["seg-1".to_string(), "seg-2".to_string()]
            );
            assert_eq!(replayed_summary.kind, SegmentKind::CompactedSummary);
            assert_eq!(replayed_summary, &summary_segment);
        }
        other => panic!("expected ContextFolded event, got {other:?}"),
    }
}
