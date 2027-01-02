#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use axon_protocol::sha256_hex;
use serde_json::{Value, json};
use soma_core::synoe_master::review_ref::parse_v2_review_ref;
use soma_core::synoe_master::{
    LineJsonServiceConfig, ProjectAuthBinding, SynoeMasterHost, TrustedServiceRegistry,
    parse_inbox_page, parse_single_inbox_item, validate_review_ref,
};
use tempfile::TempDir;

const BASE_COMMIT_GOV: &str = "1111111111111111111111111111111111111111";
const BASE_COMMIT_SOMA: &str = "2222222222222222222222222222222222222222";
const MANIFEST_SHA: &str = "3dfd2bfdf434fcde6563841b5a683e6919731c8a0d6c6c7824a9919a9013cab9";
const OTHER_MANIFEST_SHA: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const CAND_SHA: &str = "f13f090297c8cc4b9d8ce271ae3e608d475815b6ae7b5d1f093d01e2ca567837";
const OTHER_CAND_SHA: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const VERIFY_SHA: &str = "e671e2e9921d4884b745c074548dde01516db6ac856c863eefda7e32e4bb16e0";

fn gov_snap_set() -> String {
    format!("governance-snap-{}", &MANIFEST_SHA[..12])
}

fn gov_review_ref(ver_sha: &str) -> String {
    format!("rev:{}:{ver_sha}", gov_snap_set())
}

fn soma_review_ref() -> String {
    format!("rev:soma-snap-{}:{VERIFY_SHA}", &MANIFEST_SHA[..12])
}

fn make_registry(tmp: &std::path::Path) -> TrustedServiceRegistry {
    let gov_repo = tmp.join("repo-gov");
    let soma_repo = tmp.join("repo-soma");
    fs::create_dir_all(&gov_repo).unwrap();
    fs::create_dir_all(&soma_repo).unwrap();

    let mut authorized_projects = BTreeMap::new();
    authorized_projects.insert(
        "Governance".into(),
        ProjectAuthBinding {
            repo_root: gov_repo,
            baseline_commit: BASE_COMMIT_GOV.into(),
            allowed_context_ids: BTreeSet::new(),
            allowed_write_ids: BTreeSet::new(),
            has_return_channel: false,
            governance_handoff: None,
            handoff_watch_root: None,
            observation_dir: None,
        },
    );
    authorized_projects.insert(
        "Soma".into(),
        ProjectAuthBinding {
            repo_root: soma_repo,
            baseline_commit: BASE_COMMIT_SOMA.into(),
            allowed_context_ids: BTreeSet::new(),
            allowed_write_ids: BTreeSet::new(),
            has_return_channel: false,
            governance_handoff: None,
            handoff_watch_root: None,
            observation_dir: None,
        },
    );
    TrustedServiceRegistry {
        owner_id: "soma-master-local".into(),
        authorized_projects,
        ..TrustedServiceRegistry::default()
    }
}

fn make_registry_with_disk_artifacts(
    tmp: &std::path::Path,
    verif_bytes: &[u8],
    snap_set: &str,
) -> (TrustedServiceRegistry, PathBuf) {
    let mut reg = make_registry(tmp);
    let root = tmp.join("gov_root");
    let art_dir = root.join("artifacts").join(snap_set);
    fs::create_dir_all(&art_dir).unwrap();
    let verif_path = art_dir.join("verification.json");
    fs::write(&verif_path, verif_bytes).unwrap();

    let cfg_path = tmp.join("handoff-config.json");
    fs::write(
        &cfg_path,
        serde_json::to_vec(&json!({
            "schema": "synoe.handoff-config/1",
            "root": root.to_string_lossy(),
            "project": "Governance",
        }))
        .unwrap(),
    )
    .unwrap();

    reg.authorized_projects
        .get_mut("Governance")
        .unwrap()
        .governance_handoff = Some(LineJsonServiceConfig {
        service_id: "gov_handoff".into(),
        command: "python".into(),
        args: vec![
            "-I".into(),
            "synoe_handoff.py".into(),
            "--config".into(),
            cfg_path.to_string_lossy().into_owned(),
            "--stdio".into(),
        ],
        env_keys: vec![],
        work_dir: tmp.to_path_buf(),
        timeout_ms: 5000,
    });
    (reg, verif_path)
}

fn make_valid_gov_item() -> Value {
    json!({
        "cursor": 1,
        "kind": "candidate_received",
        "binding": {
            "project": "Governance",
            "goal_id": "loop-01-1523",
            "run_id": "run_loop_01_1523",
            "attempt_id": "att_03",
            "epoch": 1,
            "baseline_commit": BASE_COMMIT_GOV,
            "candidate_sha256": CAND_SHA,
        },
        "event_id": "evt_gov_01",
        "manifest_sha256": MANIFEST_SHA,
        "review_ref": gov_review_ref(VERIFY_SHA),
        "review_artifact": {
            "set": gov_snap_set(),
            "file": "verification.json",
            "sha256": VERIFY_SHA,
            "patch": format!("{}.patch", gov_snap_set()),
        },
        "index_binding": {
            "schema": "synoe.index-binding/1",
            "project": "Governance",
        },
        "state": "ready_for_review",
        "notification_category": "awaiting_review",
        "evidence_gaps": ["independent_review_missing"],
        "advisories": [],
        "received_at": "2027-01-02T09:55:23.111505Z",
    })
}

fn make_page(item: Value) -> Value {
    json!({
        "items": [item],
        "isolated_items": [],
        "next_cursor": 1,
        "has_more": false,
    })
}

fn parse_gov_item(
    reg: &TrustedServiceRegistry,
    item: Value,
) -> Result<soma_core::synoe_master::NotificationRecord, String> {
    parse_single_inbox_item(
        &item,
        reg,
        Some("Governance"),
        Some("synoe.inbox-since/2"),
        false,
        100,
    )
}

#[test]
fn positive_valid_v2_inbox_item_accepted() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path());
    let notif = parse_gov_item(&reg, make_valid_gov_item()).expect("valid item should pass");
    assert_eq!(notif.binding.project, "Governance");
    assert_eq!(
        notif.review_stage.as_deref(),
        Some("awaiting_independent_review")
    );
    assert_eq!(notif.next_step, "await_independent_review");
    assert_eq!(
        notif.review_ref.as_deref(),
        Some(gov_review_ref(VERIFY_SHA).as_str())
    );
}

#[test]
fn rejects_cross_project_review_ref_and_index_binding() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path());

    // other-ref: Governance item carrying Soma's review_ref
    let mut item = make_valid_gov_item();
    item["review_ref"] = json!(soma_review_ref());
    item["review_artifact"]["set"] = json!(format!("soma-snap-{}", &MANIFEST_SHA[..12]));
    item["review_artifact"]["patch"] = json!(format!("soma-snap-{}.patch", &MANIFEST_SHA[..12]));
    let page = parse_inbox_page(
        &make_page(item),
        0,
        &reg,
        Some("Governance"),
        Some("synoe.inbox-since/2"),
        false,
        100,
    );
    assert_eq!(
        page.notifications.len(),
        0,
        "cross-project review_ref must be rejected"
    );
    assert_eq!(page.quarantined.len(), 1);

    // index_binding project mismatch
    let mut bad_idx = make_valid_gov_item();
    bad_idx["index_binding"]["project"] = json!("Soma");
    assert!(
        parse_gov_item(&reg, bad_idx).is_err(),
        "index_binding with mismatched project must be rejected"
    );
}

#[test]
fn rejects_manifest_mismatch_and_review_artifact_tampering() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path());

    // other-manifest: manifest_sha256 does not match -snap-<hex> prefix
    let mut bad_man = make_valid_gov_item();
    bad_man["manifest_sha256"] = json!(OTHER_MANIFEST_SHA);
    assert!(
        parse_gov_item(&reg, bad_man).is_err(),
        "manifest_sha256 mismatch with review_ref snap prefix must be rejected"
    );

    // review_artifact.set mismatch
    let mut bad_set = make_valid_gov_item();
    bad_set["review_artifact"]["set"] = json!("governance-snap-000000000000");
    assert!(
        parse_gov_item(&reg, bad_set).is_err(),
        "review_artifact.set mismatch"
    );

    // review_artifact.sha256 mismatch
    let mut bad_sha = make_valid_gov_item();
    bad_sha["review_artifact"]["sha256"] = json!(OTHER_MANIFEST_SHA);
    assert!(
        parse_gov_item(&reg, bad_sha).is_err(),
        "review_artifact.sha256 mismatch"
    );

    // review_artifact.patch mismatch
    let mut bad_patch = make_valid_gov_item();
    bad_patch["review_artifact"]["patch"] = json!("wrong.patch");
    assert!(
        parse_gov_item(&reg, bad_patch).is_err(),
        "review_artifact.patch mismatch"
    );

    // review_artifact.candidate_sha256 mismatch
    let mut bad_ra_cand = make_valid_gov_item();
    bad_ra_cand["review_artifact"]["candidate_sha256"] = json!(OTHER_CAND_SHA);
    assert!(
        parse_gov_item(&reg, bad_ra_cand).is_err(),
        "review_artifact.candidate_sha256 mismatch"
    );

    // review_artifact.manifest_sha256 mismatch
    let mut bad_ra_man = make_valid_gov_item();
    bad_ra_man["review_artifact"]["manifest_sha256"] = json!(OTHER_MANIFEST_SHA);
    assert!(
        parse_gov_item(&reg, bad_ra_man).is_err(),
        "review_artifact.manifest_sha256 mismatch"
    );

    // review_artifact must be an object
    let mut bad_ra_type = make_valid_gov_item();
    bad_ra_type["review_artifact"] = json!("not-an-object");
    assert!(
        parse_gov_item(&reg, bad_ra_type).is_err(),
        "non-object review_artifact"
    );
}

#[test]
fn rejects_null_fields_other_baseline_and_short_ref() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path());

    for tag in [
        "null-manifest",
        "null-candidate",
        "null-ref",
        "other-baseline",
        "ref-short",
    ] {
        let mut item = make_valid_gov_item();
        match tag {
            "null-manifest" => item["manifest_sha256"] = Value::Null,
            "null-candidate" => item["binding"]["candidate_sha256"] = Value::Null,
            "null-ref" => item["review_ref"] = Value::Null,
            "other-baseline" => item["binding"]["baseline_commit"] = json!("c".repeat(40)),
            "ref-short" => item["review_ref"] = json!("a_short"),
            _ => unreachable!(),
        }
        assert!(
            parse_gov_item(&reg, item).is_err(),
            "case '{tag}' must be quarantined"
        );
    }

    assert!(validate_review_ref("a_short", Some("synoe.inbox-since/2"), false).is_err());
    assert!(validate_review_ref("rev:bad..snap:0000", Some("synoe.inbox-since/2"), false).is_err());
    assert!(validate_review_ref("rev:bad..snap:0000", Some("synoe.inbox-since/2"), true).is_err());
    assert_eq!(
        parse_v2_review_ref(&gov_review_ref(VERIFY_SHA)).unwrap(),
        (gov_snap_set(), VERIFY_SHA.to_string())
    );
    assert!(parse_v2_review_ref("rev:governance-snap-123:short").is_err());
    assert!(
        parse_v2_review_ref(
            "rev:.hidden:0000000000000000000000000000000000000000000000000000000000000000"
        )
        .is_err()
    );
    assert!(parse_v2_review_ref("a_short").is_err());
}

#[test]
fn enforces_disk_verification_json_binding_and_integrity() {
    let tmp = TempDir::new().unwrap();
    let snap_set = gov_snap_set();
    let verif_doc = json!({
        "schema": "synoe.local-check/1",
        "project": "Governance",
        "goal": "loop-01-1523",
        "sha256": CAND_SHA,
        "result": "passed",
    });
    let verif_bytes = serde_json::to_vec(&verif_doc).unwrap();
    let verif_sha = sha256_hex(&verif_bytes);
    let (reg, verif_path) = make_registry_with_disk_artifacts(tmp.path(), &verif_bytes, &snap_set);

    // Valid on-disk verification.json passes
    let mut valid = make_valid_gov_item();
    valid["review_ref"] = json!(gov_review_ref(&verif_sha));
    valid["review_artifact"]["sha256"] = json!(verif_sha);
    assert!(
        parse_gov_item(&reg, valid.clone()).is_ok(),
        "valid disk verification.json should pass"
    );

    // other-candidate: binding.candidate_sha256 tampered
    let mut other_cand = valid.clone();
    other_cand["binding"]["candidate_sha256"] = json!(OTHER_CAND_SHA);
    assert!(
        parse_gov_item(&reg, other_cand).is_err(),
        "tampered candidate_sha256 must fail disk verification.json check"
    );

    // Wrong goal in verification.json
    let wrong_goal_bytes = serde_json::to_vec(&json!({
        "project": "Governance",
        "goal": "other-goal",
        "sha256": CAND_SHA,
    }))
    .unwrap();
    let wrong_goal_sha = sha256_hex(&wrong_goal_bytes);
    fs::write(&verif_path, &wrong_goal_bytes).unwrap();
    let mut wrong_goal_item = valid.clone();
    wrong_goal_item["review_ref"] = json!(gov_review_ref(&wrong_goal_sha));
    wrong_goal_item["review_artifact"]["sha256"] = json!(wrong_goal_sha);
    assert!(
        parse_gov_item(&reg, wrong_goal_item).is_err(),
        "verification.json goal mismatch must fail"
    );

    // Wrong project in verification.json
    let wrong_proj_bytes = serde_json::to_vec(&json!({
        "project": "Soma",
        "goal": "loop-01-1523",
        "sha256": CAND_SHA,
    }))
    .unwrap();
    let wrong_proj_sha = sha256_hex(&wrong_proj_bytes);
    fs::write(&verif_path, &wrong_proj_bytes).unwrap();
    let mut wrong_proj_item = valid.clone();
    wrong_proj_item["review_ref"] = json!(gov_review_ref(&wrong_proj_sha));
    wrong_proj_item["review_artifact"]["sha256"] = json!(wrong_proj_sha);
    assert!(
        parse_gov_item(&reg, wrong_proj_item).is_err(),
        "verification.json project mismatch must fail"
    );

    // Tampered raw bytes (sha256 mismatch with review_ref)
    fs::write(
        &verif_path,
        b"{\"project\":\"Governance\",\"goal\":\"loop-01-1523\",\"sha256\":\"0\"}",
    )
    .unwrap();
    assert!(
        parse_gov_item(&reg, valid.clone()).is_err(),
        "verification.json byte SHA-256 mismatch must fail"
    );

    // Oversized verification.json (> 256 KiB)
    let big_bytes = vec![b' '; 262_145];
    let big_sha = sha256_hex(&big_bytes);
    fs::write(&verif_path, &big_bytes).unwrap();
    let mut big_item = valid.clone();
    big_item["review_ref"] = json!(gov_review_ref(&big_sha));
    big_item["review_artifact"]["sha256"] = json!(big_sha);
    assert!(
        parse_gov_item(&reg, big_item).is_err(),
        "oversized verification.json (>256 KiB) must fail"
    );

    // Duplicate JSON key in verification.json
    let dup_bytes = format!(
        "{{\"project\":\"Soma\",\"project\":\"Governance\",\"goal\":\"loop-01-1523\",\"sha256\":\"{CAND_SHA}\"}}"
    )
    .into_bytes();
    let dup_sha = sha256_hex(&dup_bytes);
    fs::write(&verif_path, &dup_bytes).unwrap();
    let mut dup_item = valid.clone();
    dup_item["review_ref"] = json!(gov_review_ref(&dup_sha));
    dup_item["review_artifact"]["sha256"] = json!(dup_sha);
    assert!(
        parse_gov_item(&reg, dup_item).is_err(),
        "duplicate key in verification.json must fail strict JSON parse"
    );

    // Missing verification.json when <root>/artifacts exists
    fs::remove_file(&verif_path).unwrap();
    assert!(
        parse_gov_item(&reg, valid).is_err(),
        "missing verification.json under existing artifacts dir must fail"
    );
}

#[cfg(unix)]
#[test]
fn rejects_symlink_verification_json() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let snap_set = gov_snap_set();
    let verif_bytes = serde_json::to_vec(&json!({
        "project": "Governance",
        "goal": "loop-01-1523",
        "sha256": CAND_SHA,
    }))
    .unwrap();
    let verif_sha = sha256_hex(&verif_bytes);
    let (reg, verif_path) = make_registry_with_disk_artifacts(tmp.path(), &verif_bytes, &snap_set);
    let target = tmp.path().join("outside.json");
    fs::write(&target, &verif_bytes).unwrap();
    fs::remove_file(&verif_path).unwrap();
    symlink(&target, &verif_path).unwrap();
    let mut item = make_valid_gov_item();
    item["review_ref"] = json!(gov_review_ref(&verif_sha));
    item["review_artifact"]["sha256"] = json!(verif_sha);
    assert!(
        parse_gov_item(&reg, item).is_err(),
        "symlink verification.json must fail"
    );
}

#[cfg(windows)]
#[test]
fn rejects_symlink_verification_json_if_supported() {
    use std::os::windows::fs::symlink_file;
    let tmp = TempDir::new().unwrap();
    let snap_set = gov_snap_set();
    let verif_bytes = serde_json::to_vec(&json!({
        "project": "Governance",
        "goal": "loop-01-1523",
        "sha256": CAND_SHA,
    }))
    .unwrap();
    let verif_sha = sha256_hex(&verif_bytes);
    let (reg, verif_path) = make_registry_with_disk_artifacts(tmp.path(), &verif_bytes, &snap_set);
    let target = tmp.path().join("outside.json");
    fs::write(&target, &verif_bytes).unwrap();
    fs::remove_file(&verif_path).unwrap();
    if symlink_file(&target, &verif_path).is_ok() {
        let mut item = make_valid_gov_item();
        item["review_ref"] = json!(gov_review_ref(&verif_sha));
        item["review_artifact"]["sha256"] = json!(verif_sha);
        assert!(
            parse_gov_item(&reg, item).is_err(),
            "symlink verification.json must fail"
        );
    }
}

#[test]
fn enforces_strict_state_category_allowlist_and_contradictions() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path());

    // unknown state with null category and only independent_review_missing MUST be rejected
    let mut unknown = make_valid_gov_item();
    unknown["state"] = json!("unknown");
    unknown["notification_category"] = Value::Null;
    assert!(
        parse_gov_item(&reg, unknown).is_err(),
        "state=unknown must be quarantined, never promoted to awaiting_independent_review"
    );

    // approved / passed forbidden
    for bad_state in ["approved", "passed", "merged", "accepted"] {
        let mut item = make_valid_gov_item();
        item["state"] = json!(bad_state);
        item["notification_category"] = Value::Null;
        assert!(
            parse_gov_item(&reg, item).is_err(),
            "state={bad_state} must be rejected"
        );
    }

    // unknown notification_category forbidden
    for bad_cat in ["approved", "passed", "info", ""] {
        let mut item = make_valid_gov_item();
        item["notification_category"] = json!(bad_cat);
        assert!(
            parse_gov_item(&reg, item).is_err(),
            "category={bad_cat} must be rejected"
        );
    }

    // non-string notification_category forbidden
    let mut num_cat = make_valid_gov_item();
    num_cat["notification_category"] = json!(123);
    assert!(
        parse_gov_item(&reg, num_cat).is_err(),
        "non-string category must be rejected"
    );

    // state/category contradictions rejected
    let mut c1 = make_valid_gov_item();
    c1["state"] = json!("needs_evidence");
    c1["notification_category"] = json!("awaiting_review");
    assert!(
        parse_gov_item(&reg, c1).is_err(),
        "needs_evidence + awaiting_review contradicts"
    );

    let mut c2 = make_valid_gov_item();
    c2["state"] = json!("ready_for_review");
    c2["notification_category"] = json!("blocked");
    assert!(
        parse_gov_item(&reg, c2).is_err(),
        "ready_for_review + blocked contradicts"
    );

    // only_independent_gap MUST NOT promote 'received' or 'checked' to awaiting_independent_review
    let mut recv = make_valid_gov_item();
    recv["state"] = json!("received");
    recv["notification_category"] = Value::Null;
    let parsed_recv = parse_gov_item(&reg, recv).expect("received is allowed state");
    assert_ne!(
        parsed_recv.review_stage.as_deref(),
        Some("awaiting_independent_review"),
        "only_independent_gap must not promote state=received"
    );

    let mut checked = make_valid_gov_item();
    checked["state"] = json!("checked");
    checked["notification_category"] = Value::Null;
    let parsed_checked = parse_gov_item(&reg, checked).expect("checked is allowed state");
    assert_ne!(
        parsed_checked.review_stage.as_deref(),
        Some("awaiting_independent_review"),
        "only_independent_gap must not promote state=checked"
    );

    // diagnostic/blocked allowed & disallowed states
    let mut diag_ok = json!({
        "cursor": 2,
        "kind": "diagnostic",
        "binding": {
            "project": "Governance",
            "goal_id": "loop-01-1523",
            "run_id": "run_loop_01_1523",
            "attempt_id": "att_03",
            "epoch": 1,
            "baseline_commit": BASE_COMMIT_GOV,
            "candidate_sha256": Value::Null,
        },
        "event_id": "evt_diag_01",
        "manifest_sha256": Value::Null,
        "review_ref": Value::Null,
        "state": "blocked_package",
        "notification_category": "blocked",
        "evidence_gaps": ["ready_missing"],
    });
    assert!(parse_gov_item(&reg, diag_ok.clone()).is_ok());

    diag_ok["state"] = json!("unknown");
    assert!(
        parse_gov_item(&reg, diag_ok).is_err(),
        "diagnostic state=unknown must be rejected"
    );
}

#[test]
fn rejects_object_review_ref_bypass_and_accepts_strict_object_ref() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path());

    // Object bypass with short ref_id must be rejected in synoe.inbox-since/2 (legacy_compat=false)
    let mut bypass = make_valid_gov_item();
    bypass["review_ref"] = json!({ "review_ref": "a_short" });
    assert!(
        parse_gov_item(&reg, bypass).is_err(),
        "object review_ref must not bypass v2 format via validate_ref_id"
    );

    // Valid object review_ref with full v2 format passes
    let mut valid_obj = make_valid_gov_item();
    valid_obj["review_ref"] = json!({ "review_ref": gov_review_ref(VERIFY_SHA) });
    let notif = parse_gov_item(&reg, valid_obj).expect("valid v2 object review_ref should pass");
    assert_eq!(
        notif.review_ref.as_deref(),
        Some(gov_review_ref(VERIFY_SHA).as_str())
    );
}

#[test]
fn preserves_string_and_object_advisories() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path());

    let mut item = make_valid_gov_item();
    item["advisories"] = json!([
        "plain_warning",
        { "code": "coverage_partial", "detail": "optional integration skipped" },
        { "note": "no code key" },
    ]);
    let notif = parse_gov_item(&reg, item).expect("item with object advisories should pass");
    assert_eq!(
        notif.advisories.len(),
        3,
        "object advisories must not be silently dropped"
    );
    assert_eq!(notif.advisories[0], "plain_warning");
    assert_eq!(notif.advisories[1], "coverage_partial");
    assert!(
        notif.advisories[2].contains("no code key"),
        "advisory object without code should be stably serialized, got {:?}",
        notif.advisories[2]
    );
}

fn mock_handoff_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join("soma_inbox_binding_sec_mock_v1");
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("mock_handoff.rs");
        let exe = dir.join(if cfg!(windows) { "mock_handoff.exe" } else { "mock_handoff" });
        let code = r##"
use std::io::{self, BufRead, Write};
use std::env;
fn main() {
    let args: Vec<String> = env::args().collect();
    let proj = args.get(1).map(String::as_str).unwrap_or("Governance");
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 { return; }
    let resp = if line.contains("\"capabilities\"") {
        r#"{"op":"capabilities","status":"ok","output":{"inbox_since_schema":"synoe.inbox-since/2","legacy_inbox_compat":false,"supported_ops":["capabilities","inbox_since"]},"errors":[]}"#.to_string()
    } else if proj == "Governance" {
        if line.contains("\"after_cursor\":0") {
            r#"{"op":"inbox_since","status":"ok","output":{"items":[{"cursor":1,"kind":"candidate_received","binding":{"project":"Governance","goal_id":"loop-01-1523","run_id":"run_loop_01_1523","attempt_id":"att_03","epoch":1,"baseline_commit":"1111111111111111111111111111111111111111","candidate_sha256":"f13f090297c8cc4b9d8ce271ae3e608d475815b6ae7b5d1f093d01e2ca567837"},"event_id":"evt_gov_1","manifest_sha256":"3dfd2bfdf434fcde6563841b5a683e6919731c8a0d6c6c7824a9919a9013cab9","review_ref":"rev:governance-snap-3dfd2bfdf434:e671e2e9921d4884b745c074548dde01516db6ac856c863eefda7e32e4bb16e0","state":"ready_for_review","notification_category":"awaiting_review","evidence_gaps":["independent_review_missing"]}],"isolated_items":[{"project":"Governance","event_id":"evt_up_iso","reason":"bad_manifest","kind":"candidate_received","binding":{"project":"Governance","goal_id":"loop-01-1523","run_id":"run_loop_01_1523","attempt_id":"att_03","epoch":1,"baseline_commit":"1111111111111111111111111111111111111111","candidate_sha256":"f13f090297c8cc4b9d8ce271ae3e608d475815b6ae7b5d1f093d01e2ca567837"},"manifest_sha256":"3dfd2bfdf434fcde6563841b5a683e6919731c8a0d6c6c7824a9919a9013cab9","review_ref":"rev:governance-snap-3dfd2bfdf434:e671e2e9921d4884b745c074548dde01516db6ac856c863eefda7e32e4bb16e0","state":"ready_for_review","notification_category":"awaiting_review"}],"next_cursor":1,"has_more":false},"errors":[]}"#.to_string()
        } else {
            r#"{"op":"inbox_since","status":"ok","output":{"items":[],"isolated_items":[],"next_cursor":1,"has_more":false},"errors":[]}"#.to_string()
        }
    } else if line.contains("\"after_cursor\":0") {
        r#"{"op":"inbox_since","status":"ok","output":{"items":[{"cursor":3,"kind":"candidate_received","binding":{"project":"Soma","goal_id":"loop-05-1523","run_id":"run_loop_05_1523","attempt_id":"att_03","epoch":1,"baseline_commit":"2222222222222222222222222222222222222222","candidate_sha256":"94828f22be1ac83c3124dcce0538367f837a1733b10591bb98380e439240582c"},"event_id":"evt_soma_1","manifest_sha256":"ea3632b6ed6928132c2414d3288e11118251917ca0e5730f36775b633ffb6e8a","review_ref":"rev:soma-snap-ea3632b6ed69:08e9b57e0805ed762e3a33f513f843baf9d817578cc950d2b767e6faa8684489","state":"needs_evidence","notification_category":"needs_evidence","evidence_gaps":["independent_review_missing","coverage_unknown"]}],"isolated_items":[],"next_cursor":3,"has_more":false},"errors":[]}"#.to_string()
    } else {
        r#"{"op":"inbox_since","status":"ok","output":{"items":[],"isolated_items":[],"next_cursor":3,"has_more":false},"errors":[]}"#.to_string()
    };
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{resp}");
    let _ = out.flush();
}
"##;
        fs::write(&src, code).unwrap();
        let out = Command::new("rustc")
            .args(["--edition=2024", "-O", "-o"])
            .arg(&exe)
            .arg(&src)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        exe
    })
}

#[test]
fn multi_project_independent_cursors_restart_dedup_and_upstream_isolated_never_promoted() {
    let tmp = TempDir::new().unwrap();
    let mut reg = make_registry(tmp.path());
    let exe = mock_handoff_bin().to_string_lossy().into_owned();
    for proj in ["Governance", "Soma"] {
        reg.authorized_projects
            .get_mut(proj)
            .unwrap()
            .governance_handoff = Some(LineJsonServiceConfig {
            service_id: format!("handoff_{proj}"),
            command: exe.clone(),
            args: vec![proj.into()],
            env_keys: vec![],
            work_dir: tmp.path().to_path_buf(),
            timeout_ms: 5000,
        });
    }

    // Round 0: poll Governance (cursor 0 -> 1, 1 notif + 1 upstream_isolated)
    let h0 = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let r_gov = h0.poll_inbox_for_project("Governance", 25, 100).unwrap();
    assert_eq!(r_gov.new_notifications, 1);
    assert_eq!(r_gov.quarantined_items, 1);
    assert_eq!(r_gov.next_cursor, 1);
    h0.shutdown();

    // Round 1: reopen and poll Soma (independent cursor 0 -> 3, 1 notif)
    let h1 = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let r_soma = h1.poll_inbox_for_project("Soma", 25, 101).unwrap();
    assert_eq!(r_soma.new_notifications, 1);
    assert_eq!(r_soma.next_cursor, 3);
    assert_eq!(
        h1.status().inbox_cursors.get("Governance").copied(),
        Some(1)
    );
    assert_eq!(h1.status().inbox_cursors.get("Soma").copied(), Some(3));
    h1.shutdown();

    // Round 2: reopen, re-poll both + catch_up_inbox_once + reinspect quarantined
    let h2 = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    assert_eq!(
        h2.poll_inbox_for_project("Governance", 25, 102)
            .unwrap()
            .new_notifications,
        0
    );
    assert_eq!(
        h2.poll_inbox_for_project("Soma", 25, 103)
            .unwrap()
            .new_notifications,
        0
    );
    assert_eq!(
        h2.catch_up_inbox_once(Some("Governance"), 0, 25, 104)
            .unwrap()
            .new_notifications,
        0
    );
    assert_eq!(
        h2.catch_up_inbox_once(Some("Soma"), 0, 25, 105)
            .unwrap()
            .new_notifications,
        0
    );
    assert_eq!(
        h2.reinspect_quarantined_inbox(Some("Governance"), 106)
            .unwrap(),
        0,
        "upstream_isolated item must never be promoted by reinspect"
    );
    assert_eq!(h2.list_notifications().len(), 2);
    assert_eq!(h2.status().quarantined_inbox_count, 1);
    h2.shutdown();
}
