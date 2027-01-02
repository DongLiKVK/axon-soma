#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use axon_protocol::sha256_hex;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::synoe_master::{
    BindCandidateRequest, ControlState, DecisionState, EventIngestOutcome, ExecutionState,
    HardBudgetSpec, IndependentVerdict, IntakeGoalRequest, LateReceiptRequest,
    LineJsonServiceConfig, MasterError, MasterRunRecord, PlanPreviewRequest, PreacceptRequest,
    ProjectAuthBinding, ReviewState, RunBinding, RunSource, ServiceEndpointConfig,
    SubmitAndDispatchRequest, SynoeMasterHost, TrustedServiceRegistry, compute_root_fingerprint,
    map_phase_intent_to_schema, parse_strict_json, validate_axon_phase_intent,
    validate_binding_match, validate_goal_id, validate_ref_id, validate_run_id,
    validate_sha256_hex, validate_synoe_submit_whitelist, verify_axon_status_binding,
};
use soma_core::{BridgeConfig, BridgeServerConfig, SessionBridge, start_bridge_server};
use tempfile::TempDir;
use tokio::net::TcpStream;

const BASE_COMMIT: &str = "1111111111111111111111111111111111111111";
const CAND_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CAND_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const FORBIDDEN_MERGED_EN: &str = "merged";
const FORBIDDEN_MERGED_ZH: &str = "\u{5df2}\u{5408}\u{5165}";

fn assert_no_merged_status(text: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        !lower.contains(FORBIDDEN_MERGED_EN) && !text.contains(FORBIDDEN_MERGED_ZH),
        "forbidden merge status token leaked in JSON: {text}"
    );
}

fn fixture_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join("soma_master_host_fixture_v2");
        fs::create_dir_all(&dir).expect("create fixture dir");
        let src = dir.join("fixture.rs");
        let exe_name = if cfg!(windows) {
            "fixture.exe"
        } else {
            "fixture"
        };
        let exe = dir.join(exe_name);
        fs::write(&src, FIXTURE_SRC).expect("write fixture source");
        let out = Command::new("rustc")
            .args(["--edition=2024", "-O", "-o"])
            .arg(&exe)
            .arg(&src)
            .output()
            .expect("invoke rustc for local subprocess fixture");
        assert!(
            out.status.success(),
            "rustc fixture failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        exe
    })
}

fn make_budget(max_tokens: Option<u64>, expires_at_sec: u64) -> HardBudgetSpec {
    HardBudgetSpec {
        max_total_tokens: max_tokens,
        max_cost_micros: Some(100_000),
        max_remediations: 2,
        expires_at_sec,
        free_pool_only: true,
        unknown_cost_present: false,
        spent_tokens: 0,
        spent_cost_micros: 0,
        reserved_tokens: 0,
        unknown_items: Vec::new(),
    }
}

fn make_submit(mode: &str, project: &str, goal_id: &str, idem: &str) -> Value {
    json!({
        "mode": mode,
        "project": project,
        "goal_id": goal_id,
        "idempotency_key": idem,
        "goal": "Implement bounded status filter",
        "acceptance_criteria": ["C1 filter works", "C2 default unchanged"],
        "context_ids": ["ctx1"],
        "write_ids": ["w1"],
        "max_total_tokens": 5000,
        "max_retries": 0,
        "expected_head": BASE_COMMIT,
    })
}

fn make_phase_intent(goal: &str) -> Value {
    json!({
        "mode": "plan",
        "goal": goal,
        "acceptanceCriteria": ["C1 pass"],
        "contextFiles": ["ctx1"],
        "writableFiles": ["w1"],
        "maxCostTier": "free_pool",
        "isolation": "worktree",
        "hardBudget": { "maxTotalTokens": 5000 },
        "stopConditions": ["budget_exhausted", "revoked"],
        "forbidRecursion": true,
    })
}

fn make_preview_req(project: &str, goal_id: &str, idem: &str) -> PlanPreviewRequest {
    PlanPreviewRequest {
        source_ref: "src1".into(),
        scope_ref: "scope1".into(),
        budget_ref: "budget1".into(),
        pool_ref: "pool1".into(),
        cohort_ref: "cohort1".into(),
        model_lock: None,
        query: "status filter".into(),
        submit_preview: make_submit("preview", project, goal_id, idem),
    }
}

fn make_preaccept_req() -> PreacceptRequest {
    PreacceptRequest {
        manifest_ref: "manifest1".into(),
        criteria_ref: "criteria1".into(),
        evidence_refs: vec!["tests1".into()],
        previous_findings_ref: None,
        plan_ref: "plan1".into(),
        findings_ref: "findings1".into(),
        history_ref: Some("hist1".into()),
        scope_ref: "scope1".into(),
        budget_ref: "budget1".into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_credential_file(
    dir: &Path,
    name: &str,
    binding: &RunBinding,
    reviewer: &str,
    kind: &str,
    issued_flag: bool,
    issued_at: u64,
    expires_at: u64,
    gaps: u64,
    verdict_str: &str,
) -> (PathBuf, String) {
    let path = dir.join(name);
    let doc = json!({
        "kind": kind,
        "independent_verdict_issued": issued_flag,
        "reviewer_id": reviewer,
        "executor_id": "axon-exec-01",
        "binding": binding,
        "issued_at_sec": issued_at,
        "expires_at_sec": expires_at,
        "observation_gaps": gaps,
        "verdict": verdict_str,
    });
    let bytes = serde_json::to_vec(&doc).unwrap();
    let sha = sha256_hex(&bytes);
    fs::write(&path, bytes).unwrap();
    (path, sha)
}

fn make_registry(
    work_dir: &Path,
    project: &str,
    repo_root: &Path,
    mode_tag: &str,
) -> TrustedServiceRegistry {
    let exe = fixture_bin().to_string_lossy().into_owned();
    let fp = compute_root_fingerprint(repo_root, "sha256").unwrap();
    let handoff = LineJsonServiceConfig {
        service_id: "gov_handoff".into(),
        command: exe.clone(),
        args: vec!["handoff".into(), project.into(), mode_tag.into()],
        env_keys: vec![],
        work_dir: work_dir.to_path_buf(),
        timeout_ms: 5000,
    };
    let mut authorized_projects = BTreeMap::new();
    authorized_projects.insert(
        project.to_string(),
        ProjectAuthBinding {
            repo_root: repo_root.to_path_buf(),
            baseline_commit: BASE_COMMIT.into(),
            allowed_context_ids: BTreeSet::from(["ctx1".into()]),
            allowed_write_ids: BTreeSet::from(["w1".into()]),
            has_return_channel: false,
            governance_handoff: Some(handoff.clone()),
        },
    );
    let line_cfg = |id: &str, tag: &str| LineJsonServiceConfig {
        service_id: id.into(),
        command: exe.clone(),
        args: vec!["line".into(), id.into(), tag.into()],
        env_keys: vec![],
        work_dir: work_dir.to_path_buf(),
        timeout_ms: 5000,
    };
    let mcp_cfg = |name: &str, kind: &str, tag: &str| ServiceEndpointConfig {
        name: name.into(),
        command: exe.clone(),
        args: vec![
            "mcp".into(),
            kind.into(),
            tag.into(),
            fp.clone(),
            project.into(),
        ],
        env_keys: vec![],
        work_dir: work_dir.to_path_buf(),
        read_only_hint: false,
        timeout_ms: Some(5000),
    };
    TrustedServiceRegistry {
        owner_id: "soma-master-test".into(),
        governance_mcp: Some(mcp_cfg("gov", "gov", mode_tag)),
        governance_handoff: Some(handoff),
        axon_mcp: Some(mcp_cfg("axon", "axon", mode_tag)),
        ortu: Some(line_cfg("ortu", mode_tag)),
        lydi: Some(line_cfg("lydi", mode_tag)),
        enra: Some(line_cfg("enra", mode_tag)),
        cote: Some(line_cfg("cote", mode_tag)),
        authorized_projects,
        ref_catalog: BTreeMap::from([("ctx1".into(), "ctx-locked".into())]),
        independent_review_signers: BTreeSet::from(["lydi-verifier-prod".into()]),
    }
}

fn intake(
    host: &SynoeMasterHost,
    project: &str,
    goal: &str,
    run_id: &str,
    source: RunSource,
) -> MasterRunRecord {
    host.intake_goal(
        IntakeGoalRequest {
            project: project.into(),
            goal_id: goal.into(),
            run_id: run_id.into(),
            baseline_commit: BASE_COMMIT.into(),
            source,
            goal_summary: "Implement bounded status filter".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: make_budget(Some(5000), 9_000_000_000),
            worktree_isolated: true,
        },
        1000,
    )
    .expect("intake_goal should succeed")
}

#[test]
fn full_positive_lifecycle_with_real_subprocesses() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let mut reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let cred_path = tmp.path().join("verdict_ok.json");
    reg.ref_catalog.insert(
        "cred_verdict_01".into(),
        cred_path.to_string_lossy().into_owned(),
    );
    let host = SynoeMasterHost::open(tmp.path(), reg).unwrap();

    let status = host.status();
    assert_eq!(status.delivery_mode, "catch_up_on_open");
    assert!(!status.offline_push_supported);
    assert!(!status.realtime_notifications_supported);
    assert!(status.missing_integrations.is_empty());

    let run = intake(
        &host,
        "Ortu",
        "goal-demo-01",
        "run_demo01",
        RunSource::Fixture,
    );
    assert_eq!(run.control_state, ControlState::Accepted);

    let previewed = host
        .preview_plan(
            "run_demo01",
            make_preview_req("Ortu", "goal-demo-01", "demo.01"),
            1001,
        )
        .unwrap();
    assert_eq!(previewed.control_state, ControlState::PlanPreviewed);
    assert_eq!(previewed.phase_ref.as_deref(), Some("phase_01"));
    assert!(previewed.enra_advisory.is_some());
    assert!(previewed.cote_advisory.is_some());

    let dispatched = host
        .commit_and_dispatch(
            "run_demo01",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-demo-01", "demo.01"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("bounded filter"),
                estimated_tokens: 1200,
            },
            1002,
        )
        .unwrap();
    assert_eq!(dispatched.control_state, ControlState::Running);
    assert_eq!(dispatched.execution_state, ExecutionState::Running);
    assert_eq!(dispatched.next_observe_seq, 2);
    assert_eq!(
        dispatched.external_job_id.as_deref(),
        Some("axon_job_secret_99")
    );

    let obs_log = fs::read_to_string(tmp.path().join("observe_log.txt")).unwrap_or_default();
    assert!(
        !obs_log.contains("axon_job_secret_99"),
        "private job_id leaked to observe!"
    );
    assert!(obs_log.contains("\"source_seq\":1"));

    let polled = host.poll_run("run_demo01", 1003).unwrap();
    assert_eq!(polled.control_state, ControlState::CompletedUnverified);
    assert_eq!(polled.execution_state, ExecutionState::ExecutionTerminal);
    assert_eq!(polled.budget.reserved_tokens, 0);
    assert_eq!(polled.budget.spent_tokens, 800);

    // Double poll on already terminal job MUST NOT double-count tokens.
    let polled2 = host.poll_run("run_demo01", 1004).unwrap();
    assert_eq!(polled2.budget.spent_tokens, 800);

    let p1 = host.poll_inbox(50, 1004).unwrap();
    assert_eq!(p1.items_received, 1);
    assert_eq!(p1.new_notifications, 1);
    assert_eq!(host.list_notifications().len(), 1);
    let p2 = host.poll_inbox(50, 1005).unwrap();
    assert_eq!(p2.new_notifications, 0);
    assert_eq!(host.list_notifications().len(), 1);

    let bound = host
        .bind_candidate(
            "run_demo01",
            BindCandidateRequest {
                binding: polled.binding.clone(),
                candidate_sha256: CAND_A.into(),
                diff_summary: "1 file changed".into(),
                main_repo_clean: true,
                rollback_ref: BASE_COMMIT.into(),
                unverified_boundaries: vec!["desktop_ui".into()],
                worktree_isolated: true,
            },
            1006,
        )
        .unwrap();
    let pre = host
        .run_preaccept_and_remediate("run_demo01", make_preaccept_req(), 1007)
        .unwrap();
    assert_eq!(pre.recommendation, "ready_for_independent_review");
    assert_eq!(pre.run.review_state, ReviewState::AwaitingIndependentReview);

    let (_, cred_sha) = write_credential_file(
        tmp.path(),
        "verdict_ok.json",
        &bound.binding,
        "lydi-verifier-prod",
        "lydi.review_verdict",
        true,
        1008,
        2000,
        0,
        "approved",
    );
    let decided = host
        .record_independent_verdict(
            "run_demo01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "cred_verdict_01".into(),
                credential_sha256: Some(cred_sha.clone()),
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1008,
                summary: "all checks verified".into(),
            },
            1009,
        )
        .unwrap();
    assert_eq!(decided.control_state, ControlState::AwaitingMasterDecision);
    assert_eq!(
        decided.decision_state,
        DecisionState::AwaitingMasterDecision
    );
    assert_eq!(
        decided.verified_credential_sha256.as_deref(),
        Some(cred_sha.as_str())
    );
    let pkt = decided.decision_packet.as_ref().unwrap();
    assert!(!pkt.auto_merge);
    assert_eq!(
        pkt.verified_credential_sha256.as_deref(),
        Some(cred_sha.as_str())
    );
    assert_no_merged_status(&serde_json::to_string(&decided).unwrap());
    host.shutdown();
}

#[test]
fn regression_att02_credential_artifact_and_preaccept_gate() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let mut reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let c_stale = tmp.path().join("stale.json");
    let c_exp = tmp.path().join("expired.json");
    let c_draft = tmp.path().join("draft.json");
    let c_self = tmp.path().join("self.json");
    let c_gaps = tmp.path().join("gaps.json");
    let c_valid = tmp.path().join("valid.json");
    for (k, p) in [
        ("c_stale", &c_stale),
        ("c_exp", &c_exp),
        ("c_draft", &c_draft),
        ("c_self", &c_self),
        ("c_gaps", &c_gaps),
        ("c_valid", &c_valid),
    ] {
        reg.ref_catalog
            .insert(k.into(), p.to_string_lossy().into_owned());
    }
    reg.independent_review_signers
        .insert("soma-master-test".into());
    reg.independent_review_signers.insert("axon-exec-01".into());
    let host = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    let run = intake(&host, "Ortu", "goal-cred", "run_cred01", RunSource::Fixture);
    let bound = host
        .bind_candidate(
            "run_cred01",
            BindCandidateRequest {
                binding: run.binding.clone(),
                candidate_sha256: CAND_A.into(),
                diff_summary: "d1".into(),
                main_repo_clean: true,
                rollback_ref: BASE_COMMIT.into(),
                unverified_boundaries: vec![],
                worktree_isolated: true,
            },
            1010,
        )
        .unwrap();

    // Shortcut from PreacceptPending MUST block.
    assert!(matches!(
        host.record_independent_verdict(
            "run_cred01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "missing_ref".into(),
                credential_sha256: None,
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1011,
                summary: "shortcut".into(),
            },
            1012,
        ),
        Err(MasterError::Blocked(_))
    ));

    // Pass preaccept gate -> AwaitingIndependentReview.
    host.run_preaccept_and_remediate("run_cred01", make_preaccept_req(), 1011)
        .unwrap();

    // Empty/unknown credential_ref rejected.
    assert!(matches!(
        host.record_independent_verdict(
            "run_cred01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "not_in_catalog".into(),
                credential_sha256: None,
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1011,
                summary: "missing".into(),
            },
            1012,
        ),
        Err(MasterError::Unauthorized(_))
    ));

    // Stale pre-candidate credential rejected.
    write_credential_file(
        tmp.path(),
        "stale.json",
        &bound.binding,
        "lydi-verifier-prod",
        "lydi.review_verdict",
        true,
        1005,
        2000,
        0,
        "approved",
    );
    assert!(matches!(
        host.record_independent_verdict(
            "run_cred01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "c_stale".into(),
                credential_sha256: None,
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1005,
                summary: "stale".into(),
            },
            1020,
        ),
        Err(MasterError::Unauthorized(_))
    ));

    // Expired credential rejected.
    write_credential_file(
        tmp.path(),
        "expired.json",
        &bound.binding,
        "lydi-verifier-prod",
        "lydi.review_verdict",
        true,
        1011,
        1015,
        0,
        "approved",
    );
    assert!(matches!(
        host.record_independent_verdict(
            "run_cred01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "c_exp".into(),
                credential_sha256: None,
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1011,
                summary: "exp".into(),
            },
            1020,
        ),
        Err(MasterError::Expired(_))
    ));

    // preaccept-v1-draft / independent_verdict_issued=false rejected.
    write_credential_file(
        tmp.path(),
        "draft.json",
        &bound.binding,
        "lydi-verifier-prod",
        "preaccept-v1-draft",
        false,
        1011,
        2000,
        0,
        "approved",
    );
    assert!(matches!(
        host.record_independent_verdict(
            "run_cred01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "c_draft".into(),
                credential_sha256: None,
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1011,
                summary: "draft".into(),
            },
            1020,
        ),
        Err(MasterError::Unauthorized(_))
    ));

    // Self-review (owner_id or executor_id) rejected.
    for self_id in ["soma-master-test", "axon-exec-01"] {
        write_credential_file(
            tmp.path(),
            "self.json",
            &bound.binding,
            self_id,
            "lydi.review_verdict",
            true,
            1011,
            2000,
            0,
            "approved",
        );
        assert!(matches!(
            host.record_independent_verdict(
                "run_cred01",
                IndependentVerdict {
                    binding: bound.binding.clone(),
                    reviewer_id: self_id.into(),
                    credential_ref: "c_self".into(),
                    credential_sha256: None,
                    approved: true,
                    observation_gaps: 0,
                    issued_at_sec: 1011,
                    summary: "self".into(),
                },
                1020,
            ),
            Err(MasterError::Unauthorized(_))
        ));
    }

    // Observation gaps > 0 rejected.
    write_credential_file(
        tmp.path(),
        "gaps.json",
        &bound.binding,
        "lydi-verifier-prod",
        "lydi.review_verdict",
        true,
        1011,
        2000,
        1,
        "approved",
    );
    assert!(matches!(
        host.record_independent_verdict(
            "run_cred01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "c_gaps".into(),
                credential_sha256: None,
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1011,
                summary: "gaps".into(),
            },
            1020,
        ),
        Err(MasterError::Blocked(_))
    ));

    // Valid artifact succeeds.
    let (_, valid_sha) = write_credential_file(
        tmp.path(),
        "valid.json",
        &bound.binding,
        "lydi-verifier-prod",
        "lydi.review_verdict",
        true,
        1012,
        2000,
        0,
        "approved",
    );
    let ok = host
        .record_independent_verdict(
            "run_cred01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "c_valid".into(),
                credential_sha256: Some(valid_sha),
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1012,
                summary: "ok".into(),
            },
            1020,
        )
        .unwrap();
    assert_eq!(ok.control_state, ControlState::AwaitingMasterDecision);

    // Changing candidate clears latest_preaccept, independent_verdict, and decision_packet!
    let changed = host
        .bind_candidate(
            "run_cred01",
            BindCandidateRequest {
                binding: ok.binding.clone(),
                candidate_sha256: CAND_B.into(),
                diff_summary: "d2".into(),
                main_repo_clean: true,
                rollback_ref: BASE_COMMIT.into(),
                unverified_boundaries: vec![],
                worktree_isolated: true,
            },
            1025,
        )
        .unwrap();
    assert!(changed.latest_preaccept.is_none());
    assert!(changed.independent_verdict.is_none());
    assert!(changed.decision_packet.is_none());
    assert_eq!(
        changed.review_state,
        ReviewState::InvalidatedByCandidateChange
    );
    host.shutdown();
}

#[test]
fn regression_att02_late_receipt_atomic_dedup_and_evidence_gate() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let mut reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let ev_path = tmp.path().join("meter_ev.json");
    fs::write(&ev_path, r#"{"tokens":25}"#).unwrap();
    reg.ref_catalog
        .insert("ev_meter_1".into(), ev_path.to_string_lossy().into_owned());

    let host = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let mut b = make_budget(Some(5000), 9_000_000_000);
    b.unknown_cost_present = true;
    b.unknown_items = vec!["item_x".into()];
    host.intake_goal(
        IntakeGoalRequest {
            project: "Ortu".into(),
            goal_id: "goal-late".into(),
            run_id: "run_late01".into(),
            baseline_commit: BASE_COMMIT.into(),
            source: RunSource::Fixture,
            goal_summary: "late receipt test".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: b,
            worktree_isolated: true,
        },
        1000,
    )
    .unwrap();
    host.revoke_authorization("run_late01", "stop before late receipt", 1001)
        .unwrap();

    // Clearing unknown_items without evidence_ref rejected.
    assert!(matches!(
        host.reconcile_late_receipt(
            "run_late01",
            LateReceiptRequest {
                event_id: "late_clear_bad".into(),
                tokens_delta: 0,
                cost_micros_delta: 0,
                resolved_unknown_items: vec!["item_x".into()],
                evidence_ref: None,
            },
            1002,
        ),
        Err(MasterError::Blocked(_))
    ));

    let late_req = LateReceiptRequest {
        event_id: "late_01".into(),
        tokens_delta: 25,
        cost_micros_delta: 10,
        resolved_unknown_items: vec!["item_x".into()],
        evidence_ref: Some("ev_meter_1".into()),
    };
    let r1 = host
        .reconcile_late_receipt("run_late01", late_req.clone(), 1003)
        .unwrap();
    let r2 = host
        .reconcile_late_receipt("run_late01", late_req.clone(), 1004)
        .unwrap();
    assert_eq!(r1.control_state, ControlState::Stopped);
    assert_eq!(r1.budget.spent_tokens, 25);
    assert_eq!(r1.budget.spent_cost_micros, 10);
    assert!(!r1.budget.unknown_cost_present);
    assert_eq!(r2.budget.spent_tokens, 25);
    assert_eq!(r2.budget.spent_cost_micros, 10);

    // Same event_id with different payload -> Conflict, balance unchanged!
    let conflict = host.reconcile_late_receipt(
        "run_late01",
        LateReceiptRequest {
            event_id: "late_01".into(),
            tokens_delta: 99,
            cost_micros_delta: 10,
            resolved_unknown_items: vec![],
            evidence_ref: None,
        },
        1005,
    );
    assert!(matches!(conflict, Err(MasterError::Conflict(_))));
    assert_eq!(host.get_run("run_late01").unwrap().budget.spent_tokens, 25);

    // Restart preserves dedup ledger!
    host.shutdown();
    let reopened = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    let r3 = reopened
        .reconcile_late_receipt("run_late01", late_req, 1006)
        .unwrap();
    assert_eq!(r3.budget.spent_tokens, 25);
    assert_eq!(r3.budget.spent_cost_micros, 10);
    reopened.shutdown();
}

#[test]
fn regression_att02_dual_entry_two_projects_quarantine_and_review() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-ortu");
    let repo_b = tmp.path().join("repo-lydi");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    let exe = fixture_bin().to_string_lossy().into_owned();
    let mut reg = make_registry(tmp.path(), "Ortu", &repo_a, "inbox_mixed");
    reg.authorized_projects.insert(
        "Lydi".into(),
        ProjectAuthBinding {
            repo_root: repo_b,
            baseline_commit: BASE_COMMIT.into(),
            allowed_context_ids: BTreeSet::from(["ctx1".into()]),
            allowed_write_ids: BTreeSet::from(["w1".into()]),
            has_return_channel: false,
            governance_handoff: Some(LineJsonServiceConfig {
                service_id: "gov_handoff_lydi".into(),
                command: exe,
                args: vec!["handoff".into(), "Lydi".into(), "inbox_ok".into()],
                env_keys: vec![],
                work_dir: tmp.path().to_path_buf(),
                timeout_ms: 5000,
            }),
        },
    );

    let host = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let p_a = host.poll_inbox_for_project("Ortu", 10, 1000).unwrap();
    let p_b = host.poll_inbox_for_project("Lydi", 10, 1001).unwrap();
    assert_eq!(p_a.new_notifications, 1);
    assert_eq!(p_a.quarantined_items, 1);
    assert_eq!(p_a.next_cursor, 1);
    assert_eq!(p_b.new_notifications, 1);
    assert_eq!(p_b.next_cursor, 1);
    assert_eq!(host.status().inbox_cursors.get("Ortu").copied(), Some(1));
    assert_eq!(host.status().inbox_cursors.get("Lydi").copied(), Some(1));
    assert_eq!(host.status().quarantined_inbox_count, 1);
    let notifs = host.list_notifications();
    assert_eq!(notifs.len(), 2);
    assert!(
        notifs
            .iter()
            .any(|n| n.raw_review_index.is_some() && n.review_ref.as_deref() == Some("rev_obj_1"))
    );

    // Simulated crash & reopen -> 2 distinct notifications remain, re-poll does NOT duplicate.
    drop(host);
    let reopened = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    assert!(reopened.status().reopen_readonly);
    assert_eq!(reopened.list_notifications().len(), 2);
    let r_a = reopened.poll_inbox_for_project("Ortu", 10, 1002).unwrap();
    assert_eq!(r_a.new_notifications, 0);
    let rev = reopened.inspect_review_evidence("Ortu", CAND_A).unwrap();
    assert_eq!(rev["review_stage"], "awaiting_independent_review");
    reopened.shutdown();

    // Observe failure must NOT be swallowed (must bump observation_gaps and return error).
    let tmp_obs = TempDir::new().unwrap();
    let repo_obs = tmp_obs.path().join("repo-ortu");
    fs::create_dir_all(&repo_obs).unwrap();
    let reg_obs = make_registry(tmp_obs.path(), "Ortu", &repo_obs, "observe_fail");
    let host_obs = SynoeMasterHost::open(tmp_obs.path(), reg_obs).unwrap();
    intake(
        &host_obs,
        "Ortu",
        "goal-obs",
        "run_obs01",
        RunSource::Fixture,
    );
    host_obs
        .preview_plan(
            "run_obs01",
            make_preview_req("Ortu", "goal-obs", "obs.1"),
            1000,
        )
        .unwrap();
    let err = host_obs.commit_and_dispatch(
        "run_obs01",
        SubmitAndDispatchRequest {
            submit_commit: make_submit("commit", "Ortu", "goal-obs", "obs.1"),
            policy_ref: "pol1".into(),
            axon_phase_intent: make_phase_intent("obs fail"),
            estimated_tokens: 100,
        },
        1001,
    );
    assert!(matches!(err, Err(MasterError::Blocked(_))));
    assert!(host_obs.get_run("run_obs01").unwrap().observation_gaps >= 1);
    host_obs.shutdown();
}

#[test]
fn regression_att02_real_axon_protocol_and_schema_mapping() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let fp = compute_root_fingerprint(&repo_root, "sha256").unwrap();

    // Reject headDrifted=true, authExpired=true, fingerprint mismatch, writerEnabled=false.
    let base_status = json!({
        "sessionBinding": {
            "project": "Ortu",
            "rootFingerprint": fp,
            "rootFingerprintAlgorithm": "sha256",
            "currentHead": BASE_COMMIT,
            "headDrifted": false,
            "authExpired": false,
            "writerEnabled": true,
            "hardTokenCapSupported": true,
            "worktreeIsolationEnforced": true,
            "recursionForbidden": true,
            "freePoolEnforced": true
        }
    });
    let sb = verify_axon_status_binding(&base_status, "Ortu", &repo_root, BASE_COMMIT).unwrap();
    for (k, v) in [
        ("headDrifted", json!(true)),
        ("authExpired", json!(true)),
        ("rootFingerprint", json!("deadbeef")),
        ("writerEnabled", json!(false)),
    ] {
        let mut bad = base_status.clone();
        bad["sessionBinding"][k] = v;
        assert!(verify_axon_status_binding(&bad, "Ortu", &repo_root, BASE_COMMIT).is_err());
    }

    // Lossless mapping onto top-level maxTotalTokens + requireHardTokenCap schema.
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {"type":"string"},
            "goal": {"type":"string"},
            "acceptanceCriteria": {"type":"array"},
            "contextFiles": {"type":"array"},
            "writableFiles": {"type":"array"},
            "maxTotalTokens": {"type":"integer"},
            "requireHardTokenCap": {"type":"boolean"}
        }
    });
    let mapped =
        map_phase_intent_to_schema(&make_phase_intent("filter"), Some(&schema), &sb).unwrap();
    assert_eq!(mapped["maxTotalTokens"], 5000);
    assert_eq!(mapped["requireHardTokenCap"], true);
    assert!(mapped.get("hardBudget").is_none());

    // Stop-before-send when schema lacks hard token cap OR invariant guarantee.
    let mut sb_no_iso = sb.clone();
    sb_no_iso.worktree_isolation_enforced = Some(false);
    assert!(matches!(
        map_phase_intent_to_schema(&make_phase_intent("filter"), Some(&schema), &sb_no_iso),
        Err(MasterError::Blocked(_))
    ));
    let schema_no_cap = json!({
        "type": "object",
        "properties": {
            "mode": {"type":"string"}, "goal": {"type":"string"},
            "acceptanceCriteria": {"type":"array"}, "contextFiles": {"type":"array"},
            "writableFiles": {"type":"array"}
        }
    });
    assert!(matches!(
        map_phase_intent_to_schema(&make_phase_intent("filter"), Some(&schema_no_cap), &sb),
        Err(MasterError::Blocked(_))
    ));

    // Real Axon fixture returning nested job.usage.usageKnown=false marks unknown cost.
    let reg_unk = make_registry(tmp.path(), "Ortu", &repo_root, "usage_unknown");
    let host_unk = SynoeMasterHost::open(tmp.path(), reg_unk).unwrap();
    intake(&host_unk, "Ortu", "goal-ax", "run_ax01", RunSource::Fixture);
    host_unk
        .preview_plan(
            "run_ax01",
            make_preview_req("Ortu", "goal-ax", "ax.1"),
            1000,
        )
        .unwrap();
    host_unk
        .commit_and_dispatch(
            "run_ax01",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-ax", "ax.1"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("usage unknown"),
                estimated_tokens: 100,
            },
            1001,
        )
        .unwrap();
    let done = host_unk.poll_run("run_ax01", 1002).unwrap();
    assert_eq!(done.control_state, ControlState::CompletedUnverified);
    assert!(done.budget.unknown_cost_present);
    assert!(!done.budget.unknown_items.is_empty());
    host_unk.shutdown();
}

#[test]
fn negative_duplicate_click_parallel_isolation_and_lease_takeover() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let host = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    intake(&host, "Ortu", "goal-dup", "run_dup01", RunSource::Fixture);
    let dup = host.intake_goal(
        IntakeGoalRequest {
            project: "Ortu".into(),
            goal_id: "goal-dup".into(),
            run_id: "run_dup02".into(),
            baseline_commit: BASE_COMMIT.into(),
            source: RunSource::Fixture,
            goal_summary: "dup".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: make_budget(Some(1000), 9_000_000_000),
            worktree_isolated: true,
        },
        1001,
    );
    assert!(matches!(dup, Err(MasterError::Conflict(_))));
    intake(&host, "Ortu", "goal-par-2", "run_par02", RunSource::Fixture);
    host.revoke_authorization("run_dup01", "stop only dup", 1002)
        .unwrap();
    assert_eq!(
        host.get_run("run_dup01").unwrap().control_state,
        ControlState::Stopped
    );
    assert_eq!(
        host.get_run("run_par02").unwrap().control_state,
        ControlState::Accepted
    );
    assert!(matches!(
        host.store()
            .acquire_or_takeover_lease("run_par02", "other-owner", false, 1003),
        Err(MasterError::Conflict(_))
    ));
    assert_eq!(
        host.store()
            .acquire_or_takeover_lease("run_par02", "other-owner", true, 1004)
            .unwrap(),
        2
    );
    host.shutdown();
}

#[test]
fn negative_wrong_binding_event_quarantine_gap_staging_and_reopen() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let host = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let run = intake(&host, "Ortu", "goal-ev", "run_ev01", RunSource::Fixture);
    let mut bad = run.binding.clone();
    bad.project = "OtherRepo".into();
    assert!(validate_binding_match(&run.binding, &bad, true).is_err());
    let mut stale = run.binding.clone();
    stale.epoch = 0;
    assert!(validate_binding_match(&run.binding, &stale, true).is_err());

    let ev_run = "run_evlog01";
    assert!(matches!(
        host.store()
            .record_event(
                ev_run,
                "ev_1",
                1,
                run.binding.clone(),
                "t",
                json!({"v":1}),
                100
            )
            .unwrap(),
        EventIngestOutcome::Appended { seq: 1, drained: 0 }
    ));
    assert!(matches!(
        host.store()
            .record_event(
                ev_run,
                "ev_1",
                1,
                run.binding.clone(),
                "t",
                json!({"v":1}),
                100
            )
            .unwrap(),
        EventIngestOutcome::ExactReplay { seq: 1 }
    ));
    assert!(matches!(
        host.store()
            .record_event(
                ev_run,
                "ev_1",
                1,
                run.binding.clone(),
                "t",
                json!({"v":999}),
                101
            )
            .unwrap(),
        EventIngestOutcome::Quarantined { .. }
    ));
    assert!(matches!(
        host.store()
            .record_event(
                ev_run,
                "ev_3",
                3,
                run.binding.clone(),
                "t",
                json!({"v":3}),
                102
            )
            .unwrap(),
        EventIngestOutcome::Staged { source_seq: 3 }
    ));
    assert!(matches!(
        host.store()
            .record_event(
                ev_run,
                "ev_2",
                2,
                run.binding.clone(),
                "t",
                json!({"v":2}),
                103
            )
            .unwrap(),
        EventIngestOutcome::Appended { seq: 2, drained: 1 }
    ));
    let all: Vec<u64> = host
        .events_since(ev_run, 0)
        .unwrap()
        .into_iter()
        .map(|e| e.seq)
        .collect();
    assert_eq!(all, vec![1, 2, 3]);

    drop(host);
    let reopened = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    assert!(reopened.status().reopen_readonly);
    assert!(matches!(
        reopened.intake_goal(
            IntakeGoalRequest {
                project: "Ortu".into(),
                goal_id: "goal-after".into(),
                run_id: "run_after01".into(),
                baseline_commit: BASE_COMMIT.into(),
                source: RunSource::Fixture,
                goal_summary: "block".into(),
                acceptance_criteria: vec![
                    json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"})
                ],
                budget: make_budget(Some(1000), 9_000_000_000),
                worktree_isolated: true,
            },
            2000,
        ),
        Err(MasterError::ReopenReadonly(_))
    ));
    reopened
        .confirm_reopen("operator-1", Some("reconciled".into()), 2001)
        .unwrap();
    assert!(!reopened.status().reopen_readonly);
    reopened.shutdown();
}

#[test]
fn negative_dispatch_unknown_poll_gap_revoke_and_remediation() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let reg_unk = make_registry(tmp.path(), "Ortu", &repo_root, "dispatch_unknown");
    let host_unk = SynoeMasterHost::open(tmp.path(), reg_unk).unwrap();
    intake(
        &host_unk,
        "Ortu",
        "goal-unk",
        "run_unk01",
        RunSource::Fixture,
    );
    host_unk
        .preview_plan(
            "run_unk01",
            make_preview_req("Ortu", "goal-unk", "unk.01"),
            999,
        )
        .unwrap();
    let unk = host_unk
        .commit_and_dispatch(
            "run_unk01",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-unk", "unk.01"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("unknown"),
                estimated_tokens: 777,
            },
            1000,
        )
        .unwrap();
    assert_eq!(unk.execution_state, ExecutionState::DispatchUnknown);
    assert_eq!(unk.control_state, ControlState::PausedReconciliation);
    assert_eq!(unk.budget.reserved_tokens, 777);
    assert!(matches!(
        host_unk.commit_and_dispatch(
            "run_unk01",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-unk", "unk.02"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("retry"),
                estimated_tokens: 777,
            },
            1001,
        ),
        Err(MasterError::Blocked(_))
    ));
    let stopped = host_unk
        .revoke_authorization("run_unk01", "revoked", 1005)
        .unwrap();
    assert_eq!(stopped.control_state, ControlState::Stopped);
    let rec = host_unk
        .reconcile_late_receipt(
            "run_unk01",
            LateReceiptRequest {
                event_id: "ev_late_1".into(),
                tokens_delta: 300,
                cost_micros_delta: 120,
                resolved_unknown_items: vec![],
                evidence_ref: None,
            },
            1006,
        )
        .unwrap();
    assert_eq!(rec.control_state, ControlState::Stopped);
    assert_eq!(rec.budget.spent_tokens, 300);
    host_unk.shutdown();

    // Poll fail preserves Running state & increments observation_gaps; watch flat seq=1 works.
    let tmp2 = TempDir::new().unwrap();
    let repo2 = tmp2.path().join("repo-ortu");
    fs::create_dir_all(&repo2).unwrap();
    let reg_pf = make_registry(tmp2.path(), "Ortu", &repo2, "poll_fail_watch_flat");
    let host_pf = SynoeMasterHost::open(tmp2.path(), reg_pf).unwrap();
    intake(&host_pf, "Ortu", "goal-pf", "run_pf01", RunSource::Fixture);
    host_pf
        .preview_plan(
            "run_pf01",
            make_preview_req("Ortu", "goal-pf", "pf.01"),
            999,
        )
        .unwrap();
    let acc = host_pf
        .commit_and_dispatch(
            "run_pf01",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-pf", "pf.01"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("poll fail"),
                estimated_tokens: 100,
            },
            1000,
        )
        .unwrap();
    assert_eq!(acc.control_state, ControlState::Running);
    let after = host_pf.poll_run("run_pf01", 1005).unwrap();
    assert_eq!(after.control_state, ControlState::Running);
    assert!(after.observation_gaps >= 1);
    assert_eq!(
        host_pf
            .store()
            .snapshot()
            .watch_cursors
            .get("run_pf01")
            .copied(),
        Some(1)
    );
    host_pf.shutdown();

    // Zero/exhausted budget & 2-round remediation cap.
    let tmp_cap = TempDir::new().unwrap();
    let repo_cap = tmp_cap.path().join("repo-ortu");
    fs::create_dir_all(&repo_cap).unwrap();
    let reg_cap = make_registry(tmp_cap.path(), "Ortu", &repo_cap, "remediate_diff");
    let host_cap = SynoeMasterHost::open(tmp_cap.path(), reg_cap).unwrap();
    let rc = intake(
        &host_cap,
        "Ortu",
        "goal-cap",
        "run_cap01",
        RunSource::Fixture,
    );
    let mut b = rc.binding.clone();
    for step in 0..3 {
        host_cap
            .bind_candidate(
                "run_cap01",
                BindCandidateRequest {
                    binding: b.clone(),
                    candidate_sha256: if step % 2 == 0 { CAND_A } else { CAND_B }.into(),
                    diff_summary: "d".into(),
                    main_repo_clean: true,
                    rollback_ref: BASE_COMMIT.into(),
                    unverified_boundaries: vec![],
                    worktree_isolated: true,
                },
                1001 + step,
            )
            .unwrap();
        let res = host_cap
            .run_preaccept_and_remediate("run_cap01", make_preaccept_req(), 1010 + step)
            .unwrap();
        if step < 2 {
            assert_eq!(res.run.control_state, ControlState::Remediating);
            b = res.run.binding.clone();
        } else {
            assert_eq!(res.run.control_state, ControlState::Blocked);
            assert!(
                res.run
                    .blocked_reason
                    .unwrap_or_default()
                    .contains("remediation cap")
            );
        }
    }
    host_cap.shutdown();

    // External without return channel + unknown budget emits LocalRemediationOrder.
    let tmp_ext = TempDir::new().unwrap();
    let reg_ext = make_registry(tmp_ext.path(), "Ortu", &repo_root, "remediate_same");
    let host_ext = SynoeMasterHost::open(tmp_ext.path(), reg_ext).unwrap();
    let mut unk_b = make_budget(None, 9_000_000_000);
    unk_b.unknown_cost_present = true;
    let re = host_ext
        .intake_goal(
            IntakeGoalRequest {
                project: "Ortu".into(),
                goal_id: "goal-ext".into(),
                run_id: "run_ext01".into(),
                baseline_commit: BASE_COMMIT.into(),
                source: RunSource::External,
                goal_summary: "ext".into(),
                acceptance_criteria: vec![
                    json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
                ],
                budget: unk_b,
                worktree_isolated: true,
            },
            1000,
        )
        .unwrap();
    host_ext
        .bind_candidate(
            "run_ext01",
            BindCandidateRequest {
                binding: re.binding.clone(),
                candidate_sha256: CAND_A.into(),
                diff_summary: "d".into(),
                main_repo_clean: true,
                rollback_ref: BASE_COMMIT.into(),
                unverified_boundaries: vec![],
                worktree_isolated: true,
            },
            1001,
        )
        .unwrap();
    let order = host_ext
        .run_preaccept_and_remediate("run_ext01", make_preaccept_req(), 1002)
        .unwrap()
        .remediation_order;
    assert!(order.is_some_and(|o| o.waiting_for_external));
    host_ext.shutdown();
}

#[test]
fn validation_strict_json_missing_integrations_and_enra_guard() {
    assert!(parse_strict_json(r#"{"a":1,"a":2}"#).is_err());
    assert!(parse_strict_json(r#"{"x":NaN}"#).is_err());
    assert!(validate_goal_id("a").is_err());
    assert!(validate_goal_id("goal-ok_1").is_ok());
    assert!(validate_run_id("bad_id").is_err());
    assert!(validate_run_id("run_ok01").is_ok());
    assert!(validate_sha256_hex("ABCD").is_err());
    assert!(validate_sha256_hex(CAND_A).is_ok());
    for bad_ref in ["../x", "a/b", "a\\b", "http://x", "a:b", "a b", "a;ls"] {
        assert!(validate_ref_id(bad_ref).is_err());
    }
    assert!(validate_axon_phase_intent(&json!({"mode":"edit","goal":""})).is_err());
    let mut bad_submit = make_submit("preview", "Ortu", "goal-ok", "k1");
    bad_submit["raw_path"] = json!("/etc/passwd");
    assert!(validate_synoe_submit_whitelist(&bad_submit).is_err());
    assert!(
        TrustedServiceRegistry::load_from_host_json_file(Path::new("/home/u/.codex/cfg.json"))
            .is_err()
    );

    let tmp = TempDir::new().unwrap();
    let empty_host = SynoeMasterHost::open(tmp.path(), TrustedServiceRegistry::default()).unwrap();
    assert_eq!(empty_host.status().missing_integrations.len(), 7);
    empty_host.shutdown();

    let tmp2 = TempDir::new().unwrap();
    let repo2 = tmp2.path().join("repo-ortu");
    fs::create_dir_all(&repo2).unwrap();
    let mut reg = make_registry(tmp2.path(), "Ortu", &repo2, "ok");
    reg.enra.as_mut().unwrap().args = vec!["line".into(), "enra".into(), "enra_grant_true".into()];
    let h = SynoeMasterHost::open(tmp2.path(), reg).unwrap();
    intake(&h, "Ortu", "goal-enra", "run_enra01", RunSource::Fixture);
    assert!(matches!(
        h.preview_plan(
            "run_enra01",
            make_preview_req("Ortu", "goal-enra", "enra.1"),
            1001
        ),
        Err(MasterError::Unauthorized(_))
    ));
    h.shutdown();
}

#[tokio::test]
async fn http_routes_master_status_strict_json_and_zero_merged() {
    let tmp = TempDir::new().unwrap();
    let bridge = std::sync::Arc::new(
        SessionBridge::open(BridgeConfig {
            data_dir: tmp.path().to_path_buf(),
            workspace_root: Some(tmp.path().to_path_buf()),
            gateway: None,
            engine: None,
            budget_limits: axon_budget::BudgetLimits::default(),
        })
        .unwrap(),
    );
    let server = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = server.addr();

    let (st, body) = http_req(addr, Method::GET, "/v1/synoe/master/status", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_no_merged_status(&body);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["delivery_mode"], "catch_up_on_open");
    assert_eq!(parsed["offline_push_supported"], false);
    assert_eq!(parsed["realtime_notifications_supported"], false);
    assert_eq!(parsed["missing_integrations"].as_array().unwrap().len(), 7);

    let (trav_st, _) = http_req(
        addr,
        Method::GET,
        "/v1/synoe/master/events?run_id=../../escape&since_seq=0",
        None,
    )
    .await;
    assert_eq!(trav_st, StatusCode::BAD_REQUEST);
    let (dup_st, _) = http_req(
        addr,
        Method::POST,
        "/v1/synoe/master/recovery/confirm",
        Some(r#"{"confirmed_by":"a","confirmed_by":"b"}"#),
    )
    .await;
    assert_eq!(dup_st, StatusCode::BAD_REQUEST);
    let (unk_st, _) = http_req(
        addr,
        Method::POST,
        "/v1/synoe/master/recovery/confirm",
        Some(r#"{"confirmed_by":"op","extra":1}"#),
    )
    .await;
    assert_eq!(unk_st, StatusCode::BAD_REQUEST);
    server.shutdown();
}

async fn http_req(
    addr: std::net::SocketAddr,
    method: Method,
    path: &str,
    body: Option<&str>,
) -> (StatusCode, String) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let payload = body
        .map(|s| Bytes::from(s.as_bytes().to_vec()))
        .unwrap_or_default();
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .header("content-type", "application/json")
        .body(Full::new(payload))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

const FIXTURE_SRC: &str = r#"
use std::io::{self, BufRead, Write};
use std::fs;
use std::env;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 { return; }
    let mode = &args[1];
    let kind = &args[2];
    let tag = args.get(3).map(String::as_str).unwrap_or("ok");
    let fp = args.get(4).map(String::as_str).unwrap_or("");
    let proj = args.get(5).map(String::as_str).unwrap_or("Ortu");
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    if mode == "handoff" {
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 { return; }
        let op = extract_str(&line, "op").unwrap_or_default();
        let req_sha = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let resp = match op.as_str() {
            "capabilities" => "{\"op\":\"capabilities\",\"status\":\"ok\",\"output\":{\"ops\":[\"capabilities\",\"inbox_since\",\"preview\",\"commit\",\"claim\",\"observe\"]},\"errors\":[]}".to_string(),
            "inbox_since" => {
                if tag == "inbox_mixed" {
                    "{\"op\":\"inbox_since\",\"status\":\"ok\",\"output\":{\"items\":[{\"event_id\":\"bad_1\"},{\"binding\":{\"project\":\"Ortu\",\"goal_id\":\"goal-ext-1\",\"run_id\":\"run_ext1\",\"attempt_id\":\"att_01\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":null},\"event_id\":\"inb_ortu_1\",\"kind\":\"external.submitted\",\"manifest_sha256\":null,\"review_ref\":{\"id\":\"rev_obj_1\",\"note\":\"extra\"},\"state\":\"checked\"}],\"next_cursor\":1,\"has_more\":false},\"errors\":[]}".to_string()
                } else {
                    format!("{{\"op\":\"inbox_since\",\"status\":\"ok\",\"output\":{{\"items\":[{{\"binding\":{{\"project\":\"{kind}\",\"goal_id\":\"goal-ext-1\",\"run_id\":\"run_ext_{kind}\",\"attempt_id\":\"att_01\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":null}},\"event_id\":\"inb_{kind}_1\",\"kind\":\"external.submitted\",\"manifest_sha256\":null,\"review_ref\":\"rev_1\",\"state\":\"awaiting_independent_review\"}}],\"next_cursor\":1,\"has_more\":false}},\"errors\":[]}}")
                }
            }
            "preview" => format!("{{\"op\":\"preview\",\"status\":\"ok\",\"output\":{{\"queued\":false,\"request_sha256\":\"{req_sha}\",\"phase_ref\":\"phase_01\"}},\"errors\":[]}}"),
            "commit" => format!("{{\"op\":\"commit\",\"status\":\"ok\",\"output\":{{\"run_id\":\"run_demo01\",\"request_sha256\":\"{req_sha}\"}},\"errors\":[]}}"),
            "claim" => "{\"op\":\"claim\",\"status\":\"ok\",\"output\":{\"claim_ref\":\"claim_01\",\"phase_ref\":\"phase_01\",\"state\":\"claimed\"},\"errors\":[]}".to_string(),
            "observe" => {
                if tag == "observe_fail" {
                    "{\"op\":\"observe\",\"status\":\"blocked\",\"output\":null,\"errors\":[\"observe_rejected\"]}".to_string()
                } else {
                    let _ = fs::write(env::current_dir().unwrap().join("observe_log.txt"), &line);
                    "{\"op\":\"observe\",\"status\":\"ok\",\"output\":{\"stored\":true,\"seq\":1},\"errors\":[]}".to_string()
                }
            }
            _ => format!("{{\"op\":\"{op}\",\"status\":\"blocked\",\"output\":null,\"errors\":[\"unsupported\"]}}"),
        };
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
        return;
    }

    if mode == "line" {
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 { return; }
        let binding = extract_binding_json(&line);
        let op = extract_str(&line, "op").unwrap_or_default();
        let resp = match (kind.as_str(), op.as_str()) {
            ("enra", "recall") => {
                let grant = tag == "enra_grant_true";
                format!("{{\"op\":\"recall\",\"binding\":{binding},\"status\":\"ok\",\"output\":{{\"query_scope\":{{}},\"references\":[],\"grants_execution_authority\":{grant},\"abstain_reason\":null}},\"errors\":[]}}")
            }
            ("cote", "select") => format!("{{\"op\":\"select\",\"binding\":{binding},\"status\":\"ok\",\"output\":{{\"abstained\":true,\"abstain_reason\":\"no_samples\",\"selected_model\":null,\"selection_rationale\":\"none\",\"sample_coverage\":0,\"cost_estimate\":null,\"uncertainty\":\"high\"}},\"errors\":[]}}"),
            ("ortu", "plan") => format!("{{\"op\":\"plan\",\"binding\":{binding},\"status\":\"ok\",\"output\":{{\"task_dependencies\":[],\"file_boundaries\":{{\"owned_files\":[],\"readonly_files\":[],\"forbidden_paths\":[]}},\"acceptance_criteria\":[],\"open_questions\":[],\"metadata\":{{}}}},\"errors\":[]}}"),
            ("ortu", "replan") => format!("{{\"op\":\"replan\",\"binding\":{binding},\"status\":\"ok\",\"output\":{{\"task_dependencies\":[],\"file_boundaries\":{{\"owned_files\":[],\"readonly_files\":[],\"forbidden_paths\":[]}},\"acceptance_criteria\":[],\"open_questions\":[],\"metadata\":{{}},\"affected_nodes\":[],\"preserved_nodes\":[],\"stop_reason\":null}},\"errors\":[]}}"),
            ("lydi", "preaccept") => {
                if tag == "remediate_same" {
                    format!("{{\"op\":\"preaccept\",\"binding\":{binding},\"status\":\"ok\",\"output\":{{\"recommendation\":\"remediation_recommended\",\"hard_blockers\":[],\"findings\":[{{\"finding_id\":\"F1\",\"criterion_id\":\"C1\",\"severity\":\"P1\"}}],\"coverage\":{{}},\"independent_verdict_issued\":false}},\"errors\":[]}}")
                } else if tag == "remediate_diff" {
                    let count_path = env::current_dir().unwrap().join("lydi_count.txt");
                    let n: u64 = fs::read_to_string(&count_path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
                    let _ = fs::write(&count_path, n.to_string());
                    format!("{{\"op\":\"preaccept\",\"binding\":{binding},\"status\":\"ok\",\"output\":{{\"recommendation\":\"remediation_recommended\",\"hard_blockers\":[],\"findings\":[{{\"finding_id\":\"F{n}\",\"criterion_id\":\"C1\",\"severity\":\"P1\"}}],\"coverage\":{{}},\"independent_verdict_issued\":false}},\"errors\":[]}}")
                } else {
                    format!("{{\"op\":\"preaccept\",\"binding\":{binding},\"status\":\"ok\",\"output\":{{\"recommendation\":\"ready_for_independent_review\",\"hard_blockers\":[],\"findings\":[],\"coverage\":{{}},\"independent_verdict_issued\":false}},\"errors\":[]}}")
                }
            }
            _ => format!("{{\"op\":\"{op}\",\"binding\":{binding},\"status\":\"blocked\",\"output\":null,\"errors\":[\"unsupported\"]}}"),
        };
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
        return;
    }

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break; };
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        let method = extract_str(trimmed, "method").unwrap_or_default();
        let id = extract_num(trimmed, "id").unwrap_or(0);
        if method == "notifications/initialized" { continue; }
        let result = if method == "initialize" {
            "{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"fixture\",\"version\":\"1.0\"}}".to_string()
        } else if method == "tools/list" {
            if kind == "gov" {
                "{\"tools\":[{\"name\":\"synoe_status\"},{\"name\":\"synoe_context\"},{\"name\":\"synoe_trace\"},{\"name\":\"synoe_watch\"},{\"name\":\"synoe_review\"},{\"name\":\"synoe_submit\"}]}".to_string()
            } else {
                "{\"tools\":[{\"name\":\"axon_phase\",\"inputSchema\":{\"type\":\"object\",\"additionalProperties\":false,\"properties\":{\"mode\":{\"type\":\"string\"},\"goal\":{\"type\":\"string\"},\"acceptanceCriteria\":{\"type\":\"array\"},\"contextFiles\":{\"type\":\"array\"},\"writableFiles\":{\"type\":\"array\"},\"maxTotalTokens\":{\"type\":\"integer\"},\"requireHardTokenCap\":{\"type\":\"boolean\"}}}},{\"name\":\"axon_job_status\"},{\"name\":\"axon_status\"}]}".to_string()
            }
        } else if method == "tools/call" {
            let tool = extract_str(trimmed, "name").unwrap_or_default();
            let text = handle_tool(kind, &tool, tag, fp, proj, trimmed);
            if text == "__EXIT__" { return; }
            let escaped = escape_json(&text);
            if tool == "axon_job_status" && tag.starts_with("poll_fail") {
                "{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"timeout\"}]}".to_string()
            } else {
                format!("{{\"content\":[{{\"type\":\"text\",\"text\":\"{escaped}\"}}]}}")
            }
        } else {
            "{}".to_string()
        };
        let _ = writeln!(out, "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}");
        let _ = out.flush();
    }
}

fn handle_tool(kind: &str, tool: &str, tag: &str, fp: &str, proj: &str, raw: &str) -> String {
    match (kind, tool) {
        ("gov", "synoe_review") => "{\"recommendation\":\"ready_for_independent_review\",\"independent_verdict_issued\":false}".to_string(),
        ("gov", "synoe_watch") => {
            if tag == "poll_fail_watch_flat" {
                "{\"events\":[{\"project\":\"Ortu\",\"goal_id\":\"goal-pf\",\"run_id\":\"run_pf01\",\"attempt_id\":\"att_01\",\"seq\":1,\"state\":\"running\"}]}".to_string()
            } else {
                "{\"events\":[]}".to_string()
            }
        }
        ("axon", "axon_status") => format!("{{\"sessionBinding\":{{\"project\":\"{proj}\",\"rootFingerprint\":\"{fp}\",\"rootFingerprintAlgorithm\":\"sha256\",\"currentHead\":\"1111111111111111111111111111111111111111\",\"headDrifted\":false,\"authExpired\":false,\"writerEnabled\":true,\"hardTokenCapSupported\":true,\"worktreeIsolationEnforced\":true,\"recursionForbidden\":true,\"freePoolEnforced\":true}}}}"),
        ("axon", "axon_phase") => {
            if tag == "dispatch_unknown" { "__EXIT__".to_string() }
            else { "{\"jobId\":\"axon_job_secret_99\",\"executorId\":\"axon-exec-01\",\"status\":\"accepted\"}".to_string() }
        }
        ("axon", "axon_job_status") => {
            if !raw.contains("\"jobId\"") { return "{\"job\":{\"status\":\"failed\"}}".to_string(); }
            if tag == "usage_unknown" {
                "{\"job\":{\"status\":\"completed\",\"usage\":{\"totalTokens\":null,\"usageKnown\":false}}}".to_string()
            } else {
                "{\"job\":{\"status\":\"completed\",\"usage\":{\"totalTokens\":800,\"usageKnown\":true}}}".to_string()
            }
        }
        _ => "{}".to_string(),
    }
}

fn escape_json(s: &str) -> String { s.replace('\\', "\\\\").replace('"', "\\\"") }

fn extract_str(s: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let start = s.find(&pat)? + pat.len();
    let rest = s[start..].trim_start();
    if !rest.starts_with('"') { return None; }
    let inner = &rest[1..];
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' { if let Some(n) = chars.next() { out.push(n); } }
        else if c == '"' { return Some(out); }
        else { out.push(c); }
    }
    None
}

fn extract_num(s: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let start = s.find(&pat)? + pat.len();
    let rest = s[start..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn extract_binding_json(s: &str) -> String {
    let pat = "\"binding\":";
    let Some(pos) = s.find(pat) else { return "null".to_string(); };
    let rest = s[pos + pat.len()..].trim_start();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, c) in rest.char_indices() {
        if in_str {
            if esc { esc = false; }
            else if c == '\\' { esc = true; }
            else if c == '"' { in_str = false; }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => { depth -= 1; if depth == 0 { return rest[..=i].to_string(); } }
            _ => {}
        }
    }
    "null".to_string()
}
"#;
