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

#[test]
fn checkpoint_capture_preview_and_restore_recovers_exact_bytes() {
    let dir = tempdir().expect("create temp dir");
    let data_dir = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(workspace.join("src")).expect("create workspace");

    let target = workspace.join("src").join("main.rs");
    let original = "fn main() {\n    println!(\"v1\");\n}\n";
    fs::write(&target, original).expect("write original file");

    let store = WorkspaceCheckpointStore::new(&data_dir, "sess-ckpt").expect("create store");
    let checkpoint = store
        .capture_before_write(
            &workspace,
            1,
            "before edit",
            &["src/main.rs".to_string()],
            10_000,
        )
        .expect("capture checkpoint");

    assert_eq!(checkpoint.session_id, "sess-ckpt");
    assert_eq!(checkpoint.turn_index, 1);
    assert_eq!(checkpoint.label, "before edit");
    assert_eq!(checkpoint.created_at_ms, 10_000);
    assert_eq!(checkpoint.files.len(), 1);

    let entry = &checkpoint.files[0];
    assert_eq!(entry.rel_path, "src/main.rs");
    assert!(entry.existed_before);
    assert_eq!(entry.bytes_len, original.len() as u64);
    let blob_sha = entry.blob_sha256.clone().expect("blob digest");
    assert!(is_valid_sha256_hex(&blob_sha));
    assert_eq!(blob_sha, sha256_hex(original.as_bytes()));
    assert!(store.blobs_dir().join(&blob_sha).is_file());

    assert_eq!(
        store.list_checkpoints().expect("list checkpoints"),
        vec![checkpoint.clone()]
    );
    assert_eq!(
        store
            .get_checkpoint(&checkpoint.checkpoint_id)
            .expect("get checkpoint"),
        checkpoint
    );

    // Overwrite the file with a different payload.
    let overwritten = "fn main() {\n    println!(\"v2\");\n    println!(\"extra\");\n}\n";
    fs::write(&target, overwritten).expect("overwrite file");

    let preview = store
        .preview_restore(&workspace, &checkpoint.checkpoint_id)
        .expect("preview restore");
    assert_eq!(preview.checkpoint_id, checkpoint.checkpoint_id);
    assert_eq!(preview.files.len(), 1);
    assert_eq!(preview.files[0].rel_path, "src/main.rs");
    assert_eq!(preview.files[0].action, "restore");
    assert!(preview.files[0].diff_summary.contains("lines"));
    // Preview is read-only.
    assert_eq!(
        fs::read_to_string(&target).expect("read overwritten file"),
        overwritten
    );

    let report = store
        .restore_checkpoint(&workspace, &checkpoint.checkpoint_id)
        .expect("restore checkpoint");
    assert_eq!(report.checkpoint_id, checkpoint.checkpoint_id);
    assert_eq!(report.restored_files, vec!["src/main.rs".to_string()]);
    assert!(report.deleted_files.is_empty());
    assert!(report.unchanged_files.is_empty());
    assert_eq!(
        fs::read_to_string(&target).expect("read restored file"),
        original
    );

    // A second restore is idempotent.
    let second = store
        .restore_checkpoint(&workspace, &checkpoint.checkpoint_id)
        .expect("restore checkpoint again");
    assert!(second.restored_files.is_empty());
    assert!(second.deleted_files.is_empty());
    assert_eq!(second.unchanged_files, vec!["src/main.rs".to_string()]);

    let unchanged_preview = store
        .preview_restore(&workspace, &checkpoint.checkpoint_id)
        .expect("preview after restore");
    assert_eq!(unchanged_preview.files[0].action, "unchanged");
}

#[test]
fn checkpoint_restore_deletes_files_created_after_capture() {
    let dir = tempdir().expect("create temp dir");
    let data_dir = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace");

    let store = WorkspaceCheckpointStore::new(&data_dir, "sess-created").expect("create store");
    let checkpoint = store
        .capture_before_write(
            &workspace,
            2,
            "before creating file",
            &["nested/new_file.txt".to_string()],
            11_000,
        )
        .expect("capture checkpoint");

    assert_eq!(checkpoint.files.len(), 1);
    let entry = &checkpoint.files[0];
    assert_eq!(entry.rel_path, "nested/new_file.txt");
    assert!(!entry.existed_before);
    assert!(entry.blob_sha256.is_none());
    assert_eq!(entry.bytes_len, 0);

    let preview_before = store
        .preview_restore(&workspace, &checkpoint.checkpoint_id)
        .expect("preview before creation");
    assert_eq!(preview_before.files[0].action, "unchanged");

    let created = workspace.join("nested").join("new_file.txt");
    fs::create_dir_all(created.parent().expect("parent dir")).expect("create nested dir");
    fs::write(&created, "agent wrote this\nsecond line\n").expect("write created file");

    let preview = store
        .preview_restore(&workspace, &checkpoint.checkpoint_id)
        .expect("preview restore");
    assert_eq!(preview.files[0].action, "delete");
    assert!(created.exists(), "preview must not mutate disk");

    let report = store
        .restore_checkpoint(&workspace, &checkpoint.checkpoint_id)
        .expect("restore checkpoint");
    assert_eq!(
        report.deleted_files,
        vec!["nested/new_file.txt".to_string()]
    );
    assert!(report.restored_files.is_empty());
    assert!(report.unchanged_files.is_empty());
    assert!(!created.exists(), "restore must delete the created file");

    let second = store
        .restore_checkpoint(&workspace, &checkpoint.checkpoint_id)
        .expect("restore checkpoint again");
    assert_eq!(
        second.unchanged_files,
        vec!["nested/new_file.txt".to_string()]
    );
    assert!(second.deleted_files.is_empty());
}

#[test]
fn checkpoint_listing_is_sorted_and_blobs_are_deduplicated() {
    let dir = tempdir().expect("create temp dir");
    let data_dir = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(workspace.join("src")).expect("create workspace");
    fs::write(workspace.join("src").join("lib.rs"), "pub fn a() {}\n").expect("write lib");

    let store = WorkspaceCheckpointStore::new(&data_dir, "sess-list").expect("create store");
    let later = store
        .capture_before_write(
            &workspace,
            2,
            "later",
            &["./src/lib.rs".to_string()],
            20_000,
        )
        .expect("capture later checkpoint");
    let earlier = store
        .capture_before_write(
            &workspace,
            1,
            "earlier",
            &["src/lib.rs".to_string()],
            10_000,
        )
        .expect("capture earlier checkpoint");

    assert_eq!(later.files[0].rel_path, "src/lib.rs");
    assert_eq!(earlier.files[0].rel_path, "src/lib.rs");
    assert_ne!(later.checkpoint_id, earlier.checkpoint_id);

    let listed = store.list_checkpoints().expect("list checkpoints");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].checkpoint_id, earlier.checkpoint_id);
    assert_eq!(listed[1].checkpoint_id, later.checkpoint_id);

    let blob_count = fs::read_dir(store.blobs_dir())
        .expect("read blobs dir")
        .count();
    assert_eq!(blob_count, 1, "identical content must share a single blob");
}

#[test]
fn checkpoint_store_rejects_unsafe_identifiers_and_paths() {
    let dir = tempdir().expect("create temp dir");
    let data_dir = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace");

    assert!(matches!(
        WorkspaceCheckpointStore::new(&data_dir, ""),
        Err(SessionError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        WorkspaceCheckpointStore::new(&data_dir, "   "),
        Err(SessionError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        WorkspaceCheckpointStore::new(&data_dir, "../escape"),
        Err(SessionError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        WorkspaceCheckpointStore::new(&data_dir, "nested/session"),
        Err(SessionError::InvalidIdentifier(_))
    ));

    let store = WorkspaceCheckpointStore::new(&data_dir, "sess-unsafe").expect("create store");

    for bad_path in [
        "../escape.txt",
        "nested/../../escape.txt",
        "/etc/passwd",
        "..",
        "   ",
    ] {
        let err = store
            .capture_before_write(&workspace, 1, "bad path", &[bad_path.to_string()], 9_000)
            .expect_err("capture must reject unsafe rel_path");
        assert!(
            matches!(err, SessionError::InvalidIdentifier(_)),
            "unexpected error for {bad_path}: {err:?}"
        );
    }
    assert!(store.list_checkpoints().expect("list").is_empty());

    assert!(matches!(
        store.get_checkpoint("../manifests"),
        Err(SessionError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        store.get_checkpoint(""),
        Err(SessionError::InvalidIdentifier(_))
    ));
}

#[test]
fn checkpoint_restore_rejects_tampered_manifest_paths() {
    let dir = tempdir().expect("create temp dir");
    let data_dir = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace");

    let outside_path = dir.path().join("escape.txt");
    fs::write(&outside_path, "outside payload").expect("write outside file");

    let store = WorkspaceCheckpointStore::new(&data_dir, "sess-tampered").expect("create store");
    let blob_sha = sha256_hex(b"outside payload");
    fs::write(store.blobs_dir().join(&blob_sha), b"outside payload").expect("write blob");

    let manifests_dir = store.manifests_dir().to_path_buf();
    let absolute_path = outside_path.to_str().expect("utf8 path").to_string();
    for (checkpoint_id, rel_path) in [
        ("ckpt-traversal", "../escape.txt".to_string()),
        ("ckpt-absolute", absolute_path),
    ] {
        let manifest = WorkspaceCheckpoint {
            checkpoint_id: checkpoint_id.to_string(),
            session_id: "sess-tampered".to_string(),
            turn_index: 1,
            label: "tampered".to_string(),
            created_at_ms: 1,
            files: vec![FileSnapshotEntry {
                rel_path,
                existed_before: true,
                blob_sha256: Some(blob_sha.clone()),
                bytes_len: 15,
            }],
        };
        fs::write(
            manifests_dir.join(format!("{checkpoint_id}.json")),
            serde_json::to_vec(&manifest).expect("serialize manifest"),
        )
        .expect("write manifest");

        let preview_err = store
            .preview_restore(&workspace, checkpoint_id)
            .expect_err("preview must reject unsafe rel_path");
        assert!(matches!(preview_err, SessionError::InvalidIdentifier(_)));

        let restore_err = store
            .restore_checkpoint(&workspace, checkpoint_id)
            .expect_err("restore must reject unsafe rel_path");
        assert!(matches!(restore_err, SessionError::InvalidIdentifier(_)));
    }

    assert_eq!(
        fs::read_to_string(&outside_path).expect("read outside file"),
        "outside payload"
    );
    assert!(!workspace.join("escape.txt").exists());
}

#[test]
fn fork_up_to_turn_produces_independent_ledger_with_valid_chain() {
    let dir = tempdir().expect("create temp dir");
    let original_path = dir.path().join("original.jsonl");
    let fork_path = dir.path().join("fork.jsonl");
    let mut ledger = SessionLedger::create_new(
        &original_path,
        "sess-original",
        ProtocolVersion::CURRENT,
        "model-alpha",
        "provider-test",
        8_000,
    )
    .expect("create ledger");

    ledger
        .append_event(
            8_010,
            RolloutEvent::TurnAppended {
                turn_index: 1,
                segments: vec![sample_segment("seg-1", "turn one")],
            },
        )
        .expect("append turn 1");
    let wm1 = ConfirmedWatermark {
        turn_index: 1,
        prefix_sha256: sha256_hex(b"fork-prefix-1"),
        confirmed_segment_count: 1,
    };
    ledger
        .append_event(
            8_020,
            RolloutEvent::WatermarkConfirmed {
                watermark: wm1.clone(),
            },
        )
        .expect("confirm watermark 1");
    ledger
        .append_event(
            8_030,
            RolloutEvent::TurnAppended {
                turn_index: 2,
                segments: vec![sample_segment("seg-2", "turn two")],
            },
        )
        .expect("append turn 2");
    let wm2 = ConfirmedWatermark {
        turn_index: 2,
        prefix_sha256: sha256_hex(b"fork-prefix-2"),
        confirmed_segment_count: 2,
    };
    ledger
        .append_event(
            8_040,
            RolloutEvent::WatermarkConfirmed {
                watermark: wm2.clone(),
            },
        )
        .expect("confirm watermark 2");
    ledger
        .append_event(
            8_050,
            RolloutEvent::TurnAppended {
                turn_index: 3,
                segments: vec![sample_segment("seg-3", "turn three")],
            },
        )
        .expect("append turn 3");

    let original_bytes_before = fs::read(&original_path).expect("read original ledger");
    let original_records_before = ledger.records().to_vec();
    let original_snapshot_before = ledger.snapshot().clone();
    assert_eq!(original_snapshot_before.last_seq, 6);

    let mut fork = ledger
        .fork_up_to_turn(2, "sess-fork", fork_path.clone())
        .expect("fork ledger");

    assert_eq!(fork.path(), fork_path.as_path());
    assert_eq!(fork.snapshot().session_id, "sess-fork");
    assert_eq!(fork.snapshot().model_id, "model-alpha");
    assert_eq!(fork.snapshot().provider_id, "provider-test");
    assert_eq!(fork.snapshot().last_seq, 5);
    assert_eq!(fork.snapshot().record_count, 5);
    assert_eq!(fork.confirmed_watermark(), Some(&wm2));
    assert_eq!(fork.mode(), SessionMode::WarmSession);
    assert!(matches!(
        &fork.records()[0].event,
        RolloutEvent::SessionStarted {
            model_id,
            provider_id,
            ..
        } if model_id == "model-alpha" && provider_id == "provider-test"
    ));
    for (index, record) in fork.records().iter().enumerate() {
        assert_eq!(record.seq, index as u64 + 1);
        assert_eq!(record.session_id, "sess-fork");
        record.verify_digest().expect("valid fork digest");
    }
    assert!(
        !fork.records().iter().any(|record| matches!(
            &record.event,
            RolloutEvent::TurnAppended { turn_index: 3, .. }
        )),
        "records beyond the target turn must not be copied"
    );

    // The original ledger and its file are untouched by the fork.
    assert_eq!(ledger.records(), original_records_before.as_slice());
    assert_eq!(ledger.snapshot(), &original_snapshot_before);
    assert_eq!(
        fs::read(&original_path).expect("read original ledger"),
        original_bytes_before
    );

    let replayed_fork = SessionLedger::open_replay(&fork_path).expect("replay fork");
    assert_eq!(replayed_fork.snapshot().session_id, "sess-fork");
    assert_eq!(replayed_fork.snapshot().last_seq, 5);
    assert_eq!(replayed_fork.confirmed_watermark(), Some(&wm2));
    assert_eq!(replayed_fork.records(), fork.records());

    // Appending to the fork must not touch the original.
    fork.append_event(
        8_060,
        RolloutEvent::TurnAppended {
            turn_index: 3,
            segments: vec![sample_segment("seg-fork-3", "forked turn three")],
        },
    )
    .expect("append to fork");
    assert_eq!(fork.snapshot().last_seq, 6);
    assert_eq!(
        fs::read(&original_path).expect("read original ledger"),
        original_bytes_before
    );
    assert_eq!(ledger.snapshot().last_seq, 6);

    // Appending to the original must not touch the fork.
    let fork_bytes_before = fs::read(&fork_path).expect("read fork ledger");
    ledger
        .append_event(
            8_070,
            RolloutEvent::TurnAppended {
                turn_index: 4,
                segments: vec![sample_segment("seg-4", "turn four")],
            },
        )
        .expect("append to original");
    assert_eq!(
        fs::read(&fork_path).expect("read fork ledger"),
        fork_bytes_before
    );

    let replayed_original = SessionLedger::open_replay(&original_path).expect("replay original");
    assert_eq!(replayed_original.snapshot().session_id, "sess-original");
    assert_eq!(replayed_original.snapshot().last_seq, 7);
    assert_eq!(replayed_original.confirmed_watermark(), Some(&wm2));

    let replayed_fork_after = SessionLedger::open_replay(&fork_path).expect("replay fork again");
    assert_eq!(replayed_fork_after.snapshot().session_id, "sess-fork");
    assert_eq!(replayed_fork_after.snapshot().last_seq, 6);

    // Unsafe identifiers and same-path targets are rejected.
    assert!(matches!(
        ledger.fork_up_to_turn(2, "", dir.path().join("bad-empty.jsonl")),
        Err(SessionError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        ledger.fork_up_to_turn(2, "../escape", dir.path().join("bad-traversal.jsonl")),
        Err(SessionError::InvalidIdentifier(_))
    ));
    assert!(matches!(
        ledger.fork_up_to_turn(2, "sess-dup", original_path.clone()),
        Err(SessionError::InvalidIdentifier(_))
    ));
}
