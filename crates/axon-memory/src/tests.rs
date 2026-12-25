use std::fs::{self, OpenOptions};
use std::io::Write;

use axon_protocol::{SegmentKind, TrustTier};
use tempfile::tempdir;

use crate::{
    JsonlMemoryStore, MemoryEntry, MemoryError, MemoryProvenance, MemoryQuery, MemoryScope,
    MemoryStore,
};

use crate::{import_memory_snapshot, verify_memory_snapshot};

fn snapshot_entry(id: &str) -> MemoryEntry {
    make_entry(
        id,
        "notes",
        MemoryScope::Project,
        "alpha",
        1,
        TrustTier::Agent,
        &[],
    )
}

#[test]
fn snapshot_roundtrip_and_idempotent_import() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("snapshot");
    let mut source = JsonlMemoryStore::open_or_create(dir.path().join("source")).expect("source");
    source.write_entry(snapshot_entry("a"), 1).expect("write");
    source
        .supersede_entry("a", snapshot_entry("b"), 2)
        .expect("replace");
    let active = source
        .export_snapshot(&path, false, 3)
        .expect("export active");
    assert_eq!(active.entry_count, 1);
    assert_eq!(
        verify_memory_snapshot(&path).expect("active"),
        (active, vec![snapshot_entry("b")])
    );

    let full = source.export_snapshot(&path, true, 4).expect("export full");
    let (verified, entries) = verify_memory_snapshot(&path).expect("verify");
    assert_eq!(verified, full);
    assert_eq!(full.entry_count, 2);
    assert_eq!(
        entries.iter().collect::<Vec<_>>(),
        source.list_all_entries()
    );
    let mut target = JsonlMemoryStore::open_or_create(dir.path().join("target")).expect("target");
    let first = import_memory_snapshot(&path, &mut target, 5).expect("import");
    assert_eq!(first.manifest, full);
    assert_eq!(
        (first.imported_count, first.skipped_duplicate_count),
        (2, 0)
    );
    let again = import_memory_snapshot(&path, &mut target, 6).expect("repeat");
    assert_eq!(
        (again.imported_count, again.skipped_duplicate_count),
        (0, 2)
    );
    let replay = JsonlMemoryStore::open_replay(target.path()).expect("replay");
    assert_eq!(replay.record_count(), 2);
    assert_eq!(replay.list_all_entries(), source.list_all_entries());
}

#[test]
fn snapshot_rejects_tampering_and_truncated_import() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("snapshot");
    let manifest =
        crate::export_entries_snapshot(&path, &[&snapshot_entry("a")], 1).expect("export");
    let bytes = fs::read(&path).expect("read");
    let digest = 24 + 5 + manifest.toc.entries[0].payload_len as usize;
    for offset in [
        0,
        24 + 5,
        digest,
        digest + 32,
        bytes.len() - 5,
        bytes.len() - 1,
    ] {
        let mut changed = bytes.clone();
        changed[offset] ^= 1;
        fs::write(&path, changed).expect("tamper");
        assert!(matches!(
            verify_memory_snapshot(&path),
            Err(MemoryError::SnapshotCorrupted(_))
        ));
    }
    let mut target = JsonlMemoryStore::open_or_create(dir.path().join("target")).expect("target");
    for len in [0, 23, digest, bytes.len() - 1] {
        fs::write(&path, &bytes[..len]).expect("truncate");
        assert!(matches!(
            import_memory_snapshot(&path, &mut target, 2),
            Err(MemoryError::SnapshotCorrupted(_))
        ));
        assert_eq!(target.record_count(), 0);
        assert!(target.list_all_entries().is_empty());
        assert_eq!(fs::metadata(target.path()).expect("metadata").len(), 0);
    }
}

fn make_entry(
    id: &str,
    topic: &str,
    scope: MemoryScope,
    content: &str,
    recorded_at_ms: u64,
    trust_tier: TrustTier,
    tags: &[&str],
) -> MemoryEntry {
    MemoryEntry::new(
        id,
        topic,
        scope,
        content,
        MemoryProvenance {
            source: "unit_test".to_string(),
            session_id: Some("sess-1".to_string()),
            recorded_at_ms,
            trust_tier,
            verified: true,
            tags: tags.iter().map(|s| (*s).to_string()).collect(),
        },
    )
    .expect("valid entry")
}

fn base_query(query: &str) -> MemoryQuery {
    MemoryQuery {
        query: query.to_string(),
        scope: None,
        tags: Vec::new(),
        min_trust: None,
        include_superseded: false,
        limit: 10,
        max_total_bytes: None,
    }
}

#[test]
fn roundtrip_write_and_replay_normalizes_content_and_tags() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mem.jsonl");
    let mut store = JsonlMemoryStore::open_or_create(&path).expect("create");
    let e1 = make_entry(
        "m1",
        "cache",
        MemoryScope::Project,
        "line1\r\nline2",
        100,
        TrustTier::User,
        &[" Rust ", "", "rust", "Cache"],
    );
    assert_eq!(e1.content, "line1\nline2");
    assert_eq!(e1.provenance.tags, vec!["cache", "rust"]);
    store.write_entry(e1.clone(), 100).expect("write");
    assert_eq!(store.record_count(), 1);
    assert_eq!(store.path(), path.as_path());

    let replayed = JsonlMemoryStore::open_replay(&path).expect("replay");
    assert_eq!(replayed.record_count(), 1);
    assert_eq!(replayed.get_entry("m1"), Some(&e1));
    assert_eq!(replayed.list_active(Some(MemoryScope::Project)).len(), 1);
}

#[test]
fn recall_fragment_uses_memory_recall_kind_and_never_promotes_trust() {
    let entry = make_entry(
        "m-agent",
        "notes",
        MemoryScope::SessionArchive,
        "agent observation",
        200,
        TrustTier::Agent,
        &["obs"],
    );
    let frag = entry.to_recall_fragment();
    assert_eq!(frag.id, "m-agent");
    assert_eq!(frag.kind, SegmentKind::MemoryRecall);
    assert_eq!(frag.trust_tier, TrustTier::Agent);
    assert_eq!(frag.source, "memory:notes:unit_test");
    assert_eq!(frag.token_estimate, Some(5));
}

#[test]
fn supersede_filters_old_entry_unless_included() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mem.jsonl");
    let mut store = JsonlMemoryStore::open_or_create(&path).expect("create");
    store
        .write_entry(
            make_entry(
                "m1",
                "policy",
                MemoryScope::Project,
                "alpha old rule",
                100,
                TrustTier::User,
                &[],
            ),
            100,
        )
        .expect("write");
    store
        .supersede_entry(
            "m1",
            make_entry(
                "m2",
                "policy",
                MemoryScope::Project,
                "alpha new rule",
                200,
                TrustTier::User,
                &[],
            ),
            200,
        )
        .expect("supersede");

    assert_eq!(store.record_count(), 3);
    let active_ids: Vec<&str> = store
        .list_active(None)
        .into_iter()
        .map(|e| e.entry_id.as_str())
        .collect();
    assert_eq!(active_ids, vec!["m2"]);

    let default_hits = store.recall(&base_query("alpha")).expect("recall");
    assert_eq!(default_hits.len(), 1);
    assert_eq!(default_hits[0].entry.entry_id, "m2");

    let mut inc = base_query("alpha");
    inc.include_superseded = true;
    let all_hits = store.recall(&inc).expect("recall all");
    assert_eq!(all_hits.len(), 2);

    let replayed = JsonlMemoryStore::open_replay(&path).expect("replay");
    assert_eq!(
        replayed
            .get_entry("m1")
            .and_then(|e| e.superseded_by.as_deref()),
        Some("m2")
    );
}

#[test]
fn lexical_ranking_tiebreaks_and_limit_byte_caps() {
    let dir = tempdir().expect("tempdir");
    let mut store = JsonlMemoryStore::open_or_create(dir.path().join("mem.jsonl")).expect("open");
    // topic match (3) > tag match (2) > content match (1)
    store
        .write_entry(
            make_entry(
                "c-only",
                "misc",
                MemoryScope::Project,
                "contains needle text",
                500,
                TrustTier::User,
                &[],
            ),
            500,
        )
        .expect("write");
    store
        .write_entry(
            make_entry(
                "tag-hit",
                "misc",
                MemoryScope::Project,
                "plain body",
                400,
                TrustTier::User,
                &["needle"],
            ),
            400,
        )
        .expect("write");
    store
        .write_entry(
            make_entry(
                "topic-old",
                "needle",
                MemoryScope::Project,
                "short",
                100,
                TrustTier::User,
                &[],
            ),
            100,
        )
        .expect("write");
    store
        .write_entry(
            make_entry(
                "topic-new-b",
                "needle",
                MemoryScope::Project,
                "short",
                300,
                TrustTier::User,
                &[],
            ),
            300,
        )
        .expect("write");
    store
        .write_entry(
            make_entry(
                "topic-new-a",
                "needle",
                MemoryScope::Project,
                "short",
                300,
                TrustTier::User,
                &[],
            ),
            300,
        )
        .expect("write");

    let hits = store.recall(&base_query("needle")).expect("recall");
    let ids: Vec<&str> = hits.iter().map(|h| h.entry.entry_id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "topic-new-a",
            "topic-new-b",
            "topic-old",
            "tag-hit",
            "c-only"
        ]
    );
    assert_eq!(hits[0].score, 3);
    assert_eq!(hits[3].score, 2);
    assert_eq!(hits[4].score, 1);

    let mut capped = base_query("needle");
    capped.limit = 2;
    assert_eq!(store.recall(&capped).expect("limit").len(), 2);

    let mut byte_capped = base_query("needle");
    byte_capped.max_total_bytes = Some(10); // fits two 5-byte "short" entries
    let byte_hits = store.recall(&byte_capped).expect("bytes");
    assert_eq!(byte_hits.len(), 2);
}

#[test]
fn scope_tags_and_min_trust_filters() {
    let dir = tempdir().expect("tempdir");
    let mut store = JsonlMemoryStore::open_or_create(dir.path().join("mem.jsonl")).expect("open");
    store
        .write_entry(
            make_entry(
                "e-agent",
                "deploy",
                MemoryScope::Project,
                "deploy guide",
                100,
                TrustTier::Agent,
                &["ops", "ci"],
            ),
            100,
        )
        .expect("write");
    store
        .write_entry(
            make_entry(
                "e-tool",
                "deploy",
                MemoryScope::Project,
                "deploy guide",
                100,
                TrustTier::Tool,
                &["ops"],
            ),
            100,
        )
        .expect("write");
    store
        .write_entry(
            make_entry(
                "e-user",
                "deploy",
                MemoryScope::User,
                "deploy guide",
                100,
                TrustTier::User,
                &["ops", "ci"],
            ),
            100,
        )
        .expect("write");

    let mut q = base_query("deploy");
    q.scope = Some(MemoryScope::User);
    q.min_trust = Some(TrustTier::Tool);
    q.tags = vec!["CI".to_string(), "ops".to_string()];
    let hits = store.recall(&q).expect("filtered");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.entry_id, "e-user");
    assert_eq!(hits[0].fragment.trust_tier, TrustTier::User);
}

#[test]
fn tampered_record_returns_digest_mismatch() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mem.jsonl");
    let mut store = JsonlMemoryStore::open_or_create(&path).expect("open");
    store
        .write_entry(
            make_entry(
                "m1",
                "sec",
                MemoryScope::Project,
                "original text",
                100,
                TrustTier::User,
                &[],
            ),
            100,
        )
        .expect("write");

    let raw = fs::read_to_string(&path).expect("read");
    let tampered = raw.replace("original text", "tampered text");
    fs::write(&path, tampered).expect("write tampered");

    let err = JsonlMemoryStore::open_replay(&path).expect_err("must detect tamper");
    assert!(matches!(err, MemoryError::DigestMismatch { seq: 1, .. }));
}

#[test]
fn truncated_tail_detection_and_recovery() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mem.jsonl");
    let mut store = JsonlMemoryStore::open_or_create(&path).expect("open");
    store
        .write_entry(
            make_entry(
                "m1",
                "tail",
                MemoryScope::Project,
                "valid record",
                100,
                TrustTier::User,
                &[],
            ),
            100,
        )
        .expect("write");

    let good_len = fs::metadata(&path).expect("meta").len();
    let partial = b"{\"seq\":2,\"timestamp_ms\":200";
    let mut file = OpenOptions::new().append(true).open(&path).expect("append");
    file.write_all(partial).expect("write partial");
    file.sync_data().expect("sync");

    let err = JsonlMemoryStore::open_replay(&path).expect_err("must detect truncated tail");
    assert_eq!(
        err,
        MemoryError::TruncatedTailLine {
            line_number: 2,
            byte_offset: good_len,
        }
    );

    let (recovered, report) =
        JsonlMemoryStore::recover_truncated_tail(&path).expect("recover tail");
    assert_eq!(report.original_len_bytes, good_len + partial.len() as u64);
    assert_eq!(report.truncated_to_bytes, good_len);
    assert_eq!(report.discarded_bytes, partial.len() as u64);
    assert_eq!(report.recovered_records, 1);
    assert!(recovered.get_entry("m1").is_some());
    assert_eq!(fs::metadata(&path).expect("meta").len(), good_len);
}

#[test]
fn rejects_duplicate_id_missing_old_id_empty_query_and_bad_integrity() {
    let dir = tempdir().expect("tempdir");
    let mut store = JsonlMemoryStore::open_or_create(dir.path().join("mem.jsonl")).expect("open");
    let e1 = make_entry(
        "m1",
        "dup",
        MemoryScope::Project,
        "hello",
        100,
        TrustTier::User,
        &[],
    );
    store.write_entry(e1.clone(), 100).expect("write");

    assert_eq!(
        store.write_entry(e1.clone(), 101),
        Err(MemoryError::DuplicateEntryId("m1".to_string()))
    );
    assert_eq!(
        store.supersede_entry(
            "missing",
            make_entry(
                "m2",
                "dup",
                MemoryScope::Project,
                "world",
                102,
                TrustTier::User,
                &[],
            ),
            102,
        ),
        Err(MemoryError::EntryNotFound("missing".to_string()))
    );
    assert_eq!(
        store.recall(&base_query("   ")),
        Err(MemoryError::EmptyQuery)
    );

    let mut bad = e1;
    bad.content_sha256 = "0".repeat(64);
    assert!(matches!(
        bad.verify_integrity(),
        Err(MemoryError::InvalidEntry(_))
    ));
}
