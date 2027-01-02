#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::synoe_master::{
    BindCandidateRequest, ControlState, DecisionState, EventIngestOutcome, ExecutionState,
    HardBudgetSpec, IndependentVerdict, IntakeGoalRequest, LineJsonServiceConfig, MasterError,
    PlanPreviewRequest, PreacceptRequest, ProjectAuthBinding, ReviewState, RunSource,
    ServiceEndpointConfig, SubmitAndDispatchRequest, SynoeMasterHost, TrustedServiceRegistry,
    parse_strict_json, validate_axon_phase_intent, validate_binding_match, validate_goal_id,
    validate_ref_id, validate_run_id, validate_sha256_hex, validate_synoe_submit_whitelist,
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
        let dir = std::env::temp_dir().join("soma_master_host_fixture_v1");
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

fn make_registry(
    work_dir: &Path,
    project: &str,
    repo_root: &Path,
    mode_tag: &str,
) -> TrustedServiceRegistry {
    let exe = fixture_bin().to_string_lossy().into_owned();
    let mut authorized_projects = BTreeMap::new();
    authorized_projects.insert(
        project.to_string(),
        ProjectAuthBinding {
            repo_root: repo_root.to_path_buf(),
            baseline_commit: BASE_COMMIT.into(),
            allowed_context_ids: BTreeSet::from(["ctx1".into()]),
            allowed_write_ids: BTreeSet::from(["w1".into()]),
            has_return_channel: false,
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
            repo_root.to_string_lossy().into_owned(),
        ],
        env_keys: vec![],
        work_dir: work_dir.to_path_buf(),
        read_only_hint: false,
        timeout_ms: Some(5000),
    };
    TrustedServiceRegistry {
        owner_id: "soma-master-test".into(),
        governance_mcp: Some(mcp_cfg("gov", "gov", mode_tag)),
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
) -> soma_core::synoe_master::MasterRunRecord {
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
    let reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let host = SynoeMasterHost::open(tmp.path(), reg).unwrap();

    let status = host.status();
    assert_eq!(status.delivery_mode, "catch_up_on_open");
    assert!(!status.offline_push_supported);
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
            PlanPreviewRequest {
                source_ref: "src1".into(),
                scope_ref: "scope1".into(),
                budget_ref: "budget1".into(),
                pool_ref: "pool1".into(),
                cohort_ref: "cohort1".into(),
                model_lock: None,
                query: "status filter".into(),
                submit_preview: make_submit("preview", "Ortu", "goal-demo-01", "demo.01"),
            },
            1001,
        )
        .unwrap();
    assert_eq!(previewed.control_state, ControlState::PlanPreviewed);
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
    assert_eq!(
        dispatched.external_job_id.as_deref(),
        Some("axon_job_secret_99")
    );

    // Verify observe redacted private job_id (stored log in tmp dir).
    let obs_log = fs::read_to_string(tmp.path().join("observe_log.txt")).unwrap_or_default();
    assert!(
        !obs_log.contains("axon_job_secret_99"),
        "private job_id leaked to observe!"
    );

    // Poll transitions accepted async job to CompletedUnverified (NOT approved/decision).
    let polled = host.poll_run("run_demo01", 1003).unwrap();
    assert_eq!(polled.control_state, ControlState::CompletedUnverified);
    assert_eq!(polled.execution_state, ExecutionState::ExecutionTerminal);
    assert_eq!(polled.budget.reserved_tokens, 0);
    assert_eq!(polled.budget.spent_tokens, 800);

    // Poll inbox twice -> duplicate external delivery creates only 1 notification (no cursor_marker)!
    let p1 = host.poll_inbox(50, 1004).unwrap();
    assert_eq!(p1.items_received, 1);
    assert_eq!(p1.new_notifications, 1);
    assert_eq!(host.list_notifications().len(), 1);
    assert_eq!(host.status().pending_notifications, 1);
    let p2 = host.poll_inbox(50, 1005).unwrap();
    assert_eq!(p2.new_notifications, 0);
    assert_eq!(host.list_notifications().len(), 1);

    // Bind candidate and run Lydi preaccept -> ready_for_independent_review.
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

    // Trusted independent verdict -> AwaitingMasterDecision, auto_merge=false.
    let decided = host
        .record_independent_verdict(
            "run_demo01",
            IndependentVerdict {
                binding: bound.binding.clone(),
                reviewer_id: "lydi-verifier-prod".into(),
                credential_ref: "cred_verdict_01".into(),
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1008,
                summary: "all checks verified".into(),
            },
            1008,
        )
        .unwrap();
    assert_eq!(decided.control_state, ControlState::AwaitingMasterDecision);
    assert_eq!(
        decided.decision_state,
        DecisionState::AwaitingMasterDecision
    );
    let pkt = decided.decision_packet.as_ref().unwrap();
    assert!(!pkt.auto_merge);
    assert_no_merged_status(&serde_json::to_string(&decided).unwrap());
    host.shutdown();
}

#[test]
fn negative_duplicate_click_parallel_isolation_and_lease_takeover() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let host = SynoeMasterHost::open(tmp.path(), reg).unwrap();

    intake(&host, "Ortu", "goal-dup", "run_dup01", RunSource::Fixture);
    // Duplicate active chain for same (project, goal_id) rejected.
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

    // Two parallel distinct goals stay completely isolated.
    intake(&host, "Ortu", "goal-par-2", "run_par02", RunSource::Fixture);
    assert_eq!(host.list_runs().len(), 2);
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

    // Non-takeover lease contention rejected; takeover bumps epoch.
    assert!(matches!(
        host.store()
            .acquire_or_takeover_lease("run_par02", "other-owner", false, 1003),
        Err(MasterError::Conflict(_))
    ));
    let new_epoch = host
        .store()
        .acquire_or_takeover_lease("run_par02", "other-owner", true, 1004)
        .unwrap();
    assert_eq!(new_epoch, 2);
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

    // Wrong project/attempt/stale epoch rejected BEFORE cache or cursor write.
    let mut bad = run.binding.clone();
    bad.project = "OtherRepo".into();
    assert!(validate_binding_match(&run.binding, &bad, true).is_err());
    let mut stale = run.binding.clone();
    stale.epoch = 0;
    assert!(validate_binding_match(&run.binding, &stale, true).is_err());
    assert_eq!(
        host.store()
            .snapshot()
            .watch_cursors
            .get("run_ev01")
            .copied()
            .unwrap_or(0),
        0
    );

    // Exact replay = noop; conflict = quarantined; gap = staged then drained!
    let ev_run = "run_evlog01";
    let ev1 = host
        .store()
        .record_event(
            ev_run,
            "ev_1",
            1,
            run.binding.clone(),
            "t",
            json!({"v":1}),
            100,
        )
        .unwrap();
    assert!(matches!(
        ev1,
        EventIngestOutcome::Appended { seq: 1, drained: 0 }
    ));
    let replay = host
        .store()
        .record_event(
            ev_run,
            "ev_1",
            1,
            run.binding.clone(),
            "t",
            json!({"v":1}),
            100,
        )
        .unwrap();
    assert!(matches!(replay, EventIngestOutcome::ExactReplay { seq: 1 }));
    let bad_ev = host
        .store()
        .record_event(
            ev_run,
            "ev_1",
            1,
            run.binding.clone(),
            "t",
            json!({"v":999}),
            101,
        )
        .unwrap();
    assert!(matches!(bad_ev, EventIngestOutcome::Quarantined { .. }));
    assert_eq!(host.store().quarantined_events(ev_run).unwrap().len(), 1);
    let staged = host
        .store()
        .record_event(
            ev_run,
            "ev_3",
            3,
            run.binding.clone(),
            "t",
            json!({"v":3}),
            102,
        )
        .unwrap();
    assert!(matches!(
        staged,
        EventIngestOutcome::Staged { source_seq: 3 }
    ));
    assert_eq!(host.events_since(ev_run, 0).unwrap().len(), 1);
    let filled = host
        .store()
        .record_event(
            ev_run,
            "ev_2",
            2,
            run.binding.clone(),
            "t",
            json!({"v":2}),
            103,
        )
        .unwrap();
    assert!(matches!(
        filled,
        EventIngestOutcome::Appended { seq: 2, drained: 1 }
    ));
    let all: Vec<u64> = host
        .events_since(ev_run, 0)
        .unwrap()
        .into_iter()
        .map(|e| e.seq)
        .collect();
    assert_eq!(all, vec![1, 2, 3]);

    // Drop WITHOUT clean shutdown -> reopen enters reopen_readonly halting new actions.
    drop(host);
    let reopened = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    assert!(reopened.status().reopen_readonly);
    let blocked = reopened.intake_goal(
        IntakeGoalRequest {
            project: "Ortu".into(),
            goal_id: "goal-after".into(),
            run_id: "run_after01".into(),
            baseline_commit: BASE_COMMIT.into(),
            source: RunSource::Fixture,
            goal_summary: "should block".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: make_budget(Some(1000), 9_000_000_000),
            worktree_isolated: true,
        },
        2000,
    );
    assert!(matches!(blocked, Err(MasterError::ReopenReadonly(_))));
    reopened
        .confirm_reopen("operator-1", Some("reconciled".into()), 2001)
        .unwrap();
    assert!(!reopened.status().reopen_readonly);
    reopened.shutdown();
}

#[test]
fn negative_dispatch_unknown_poll_gap_late_receipt_and_revoke() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();

    // Dispatch unknown keeps reservation & pauses reconciliation (no auto-redispatch).
    let reg_unk = make_registry(tmp.path(), "Ortu", &repo_root, "dispatch_unknown");
    let host_unk = SynoeMasterHost::open(tmp.path(), reg_unk).unwrap();
    intake(
        &host_unk,
        "Ortu",
        "goal-unk",
        "run_unk01",
        RunSource::Fixture,
    );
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

    // Revoke mid-execution -> Stopped; late receipt reconciles cost ONLY (no resurrection).
    let stopped = host_unk
        .revoke_authorization("run_unk01", "user revoked", 1005)
        .unwrap();
    assert_eq!(stopped.control_state, ControlState::Stopped);
    assert!(stopped.revoked);
    let reconciled = host_unk
        .reconcile_late_receipt(
            "run_unk01",
            soma_core::synoe_master::LateReceiptRequest {
                event_id: "ev_late_1".into(),
                tokens_delta: 300,
                cost_micros_delta: 120,
                resolved_unknown_items: vec![],
            },
            1006,
        )
        .unwrap();
    assert_eq!(reconciled.control_state, ControlState::Stopped);
    assert_eq!(reconciled.budget.spent_tokens, 300);
    assert_eq!(reconciled.budget.spent_cost_micros, 120);
    host_unk.shutdown();

    // Poll error after acceptance preserves Running state & increments observation_gaps.
    let tmp2 = TempDir::new().unwrap();
    let repo2 = tmp2.path().join("repo-ortu");
    fs::create_dir_all(&repo2).unwrap();
    let reg_pf = make_registry(tmp2.path(), "Ortu", &repo2, "poll_fail");
    let host_pf = SynoeMasterHost::open(tmp2.path(), reg_pf).unwrap();
    intake(&host_pf, "Ortu", "goal-pf", "run_pf01", RunSource::Fixture);
    let accepted = host_pf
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
    assert_eq!(accepted.control_state, ControlState::Running);
    let after_poll = host_pf.poll_run("run_pf01", 1005).unwrap();
    assert_eq!(after_poll.control_state, ControlState::Running);
    assert!(after_poll.observation_gaps >= 1);
    host_pf.shutdown();
}

#[test]
fn negative_budget_expiry_enra_auth_and_remediation_guards() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();

    // Unknown hard budget blocks dispatch.
    let mut reg = make_registry(tmp.path(), "Ortu", &repo_root, "ok");
    let host = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    host.intake_goal(
        IntakeGoalRequest {
            project: "Ortu".into(),
            goal_id: "goal-unb".into(),
            run_id: "run_unb01".into(),
            baseline_commit: BASE_COMMIT.into(),
            source: RunSource::Fixture,
            goal_summary: "unknown budget".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: make_budget(None, 9_000_000_000),
            worktree_isolated: true,
        },
        1000,
    )
    .unwrap();
    assert!(matches!(
        host.commit_and_dispatch(
            "run_unb01",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-unb", "unb.01"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("x"),
                estimated_tokens: 10,
            },
            1001,
        ),
        Err(MasterError::Budget(_))
    ));

    // Expired authorization halts new action.
    let exp = host.intake_goal(
        IntakeGoalRequest {
            project: "Ortu".into(),
            goal_id: "goal-exp".into(),
            run_id: "run_exp01".into(),
            baseline_commit: BASE_COMMIT.into(),
            source: RunSource::Fixture,
            goal_summary: "exp".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: make_budget(Some(5000), 1000),
            worktree_isolated: true,
        },
        1000,
    );
    assert!(matches!(exp, Err(MasterError::Expired(_))));

    // Missing independent verdict credential rejected; candidate change invalidates old approval.
    let r = intake(&host, "Ortu", "goal-ver", "run_ver01", RunSource::Fixture);
    let b1 = host
        .bind_candidate(
            "run_ver01",
            BindCandidateRequest {
                binding: r.binding.clone(),
                candidate_sha256: CAND_A.into(),
                diff_summary: "d1".into(),
                main_repo_clean: true,
                rollback_ref: BASE_COMMIT.into(),
                unverified_boundaries: vec![],
                worktree_isolated: true,
            },
            1001,
        )
        .unwrap();
    let bad_ver = host.record_independent_verdict(
        "run_ver01",
        IndependentVerdict {
            binding: b1.binding.clone(),
            reviewer_id: "untrusted-agent".into(),
            credential_ref: "".into(),
            approved: true,
            observation_gaps: 0,
            issued_at_sec: 1002,
            summary: "fake".into(),
        },
        1002,
    );
    assert!(matches!(bad_ver, Err(MasterError::Unauthorized(_))));
    host.record_independent_verdict(
        "run_ver01",
        IndependentVerdict {
            binding: b1.binding.clone(),
            reviewer_id: "lydi-verifier-prod".into(),
            credential_ref: "cred_ok".into(),
            approved: true,
            observation_gaps: 0,
            issued_at_sec: 1002,
            summary: "ok".into(),
        },
        1002,
    )
    .unwrap();
    let invalidated = host
        .bind_candidate(
            "run_ver01",
            BindCandidateRequest {
                binding: b1.binding.clone(),
                candidate_sha256: CAND_B.into(),
                diff_summary: "d2".into(),
                main_repo_clean: true,
                rollback_ref: BASE_COMMIT.into(),
                unverified_boundaries: vec![],
                worktree_isolated: true,
            },
            1003,
        )
        .unwrap();
    assert_eq!(
        invalidated.review_state,
        ReviewState::InvalidatedByCandidateChange
    );
    assert!(invalidated.independent_verdict.is_none());
    assert!(invalidated.decision_packet.is_none());
    host.shutdown();

    // Enra grants_execution_authority=true rejected.
    let tmp_enra = TempDir::new().unwrap();
    reg.enra.as_mut().unwrap().args = vec!["line".into(), "enra".into(), "enra_grant_true".into()];
    let host_enra = SynoeMasterHost::open(tmp_enra.path(), reg.clone()).unwrap();
    intake(
        &host_enra,
        "Ortu",
        "goal-enra",
        "run_enra01",
        RunSource::Fixture,
    );
    let enra_err = host_enra.preview_plan(
        "run_enra01",
        PlanPreviewRequest {
            source_ref: "src1".into(),
            scope_ref: "scope1".into(),
            budget_ref: "budget1".into(),
            pool_ref: "pool1".into(),
            cohort_ref: "cohort1".into(),
            model_lock: None,
            query: "q".into(),
            submit_preview: make_submit("preview", "Ortu", "goal-enra", "enra.01"),
        },
        1001,
    );
    assert!(matches!(enra_err, Err(MasterError::Unauthorized(_))));
    host_enra.shutdown();

    // Remediation: external without return channel -> LocalRemediationOrder.
    let tmp_ext = TempDir::new().unwrap();
    let reg_ext = make_registry(tmp_ext.path(), "Ortu", &repo_root, "remediate_same");
    let host_ext = SynoeMasterHost::open(tmp_ext.path(), reg_ext).unwrap();
    let re = intake(
        &host_ext,
        "Ortu",
        "goal-ext",
        "run_ext01",
        RunSource::External,
    );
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
    let ext_res = host_ext
        .run_preaccept_and_remediate("run_ext01", make_preaccept_req(), 1002)
        .unwrap();
    assert!(ext_res.remediation_order.is_some());
    assert!(ext_res.remediation_order.unwrap().waiting_for_external);
    host_ext.shutdown();

    // Autonomous 2x same-cause no-progress stops!
    let tmp_np = TempDir::new().unwrap();
    let reg_np = make_registry(tmp_np.path(), "Ortu", &repo_root, "remediate_same");
    let host_np = SynoeMasterHost::open(tmp_np.path(), reg_np).unwrap();
    let rnp = intake(&host_np, "Ortu", "goal-np", "run_np01", RunSource::Fixture);
    host_np
        .bind_candidate(
            "run_np01",
            BindCandidateRequest {
                binding: rnp.binding.clone(),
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
    let r1 = host_np
        .run_preaccept_and_remediate("run_np01", make_preaccept_req(), 1002)
        .unwrap();
    assert_eq!(r1.run.control_state, ControlState::Remediating);
    assert_eq!(r1.run.binding.attempt_id, "att_02");
    host_np
        .bind_candidate(
            "run_np01",
            BindCandidateRequest {
                binding: r1.run.binding.clone(),
                candidate_sha256: CAND_B.into(),
                diff_summary: "d2".into(),
                main_repo_clean: true,
                rollback_ref: BASE_COMMIT.into(),
                unverified_boundaries: vec![],
                worktree_isolated: true,
            },
            1003,
        )
        .unwrap();
    let r2 = host_np
        .run_preaccept_and_remediate("run_np01", make_preaccept_req(), 1004)
        .unwrap();
    assert_eq!(r2.run.control_state, ControlState::Blocked);
    assert!(
        r2.run
            .blocked_reason
            .unwrap_or_default()
            .contains("same-cause")
    );
    host_np.shutdown();

    // Remediation cap (2) stops after 2 distinct remediations!
    let tmp_cap = TempDir::new().unwrap();
    let reg_cap = make_registry(tmp_cap.path(), "Ortu", &repo_root, "remediate_diff");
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
}

#[test]
fn validation_strict_json_missing_integrations_and_http_routes() {
    assert!(parse_strict_json(r#"{"a":1,"a":2}"#).is_err());
    assert!(parse_strict_json(r#"{"x":NaN}"#).is_err());
    assert!(validate_goal_id("a").is_err());
    assert!(validate_goal_id("-bad").is_err());
    assert!(validate_goal_id("goal-ok_1").is_ok());
    assert!(validate_run_id("bad_id").is_err());
    assert!(validate_run_id("run_ok01").is_ok());
    assert!(validate_sha256_hex("ABCD").is_err());
    assert!(validate_sha256_hex(CAND_A).is_ok());
    for bad_ref in ["../x", "a/b", "a\\b", "http://x", "a:b", "a b", "a;ls"] {
        assert!(validate_ref_id(bad_ref).is_err(), "should reject {bad_ref}");
    }
    let bad_intent = json!({ "mode": "edit", "goal": "" });
    let err = validate_axon_phase_intent(&bad_intent)
        .unwrap_err()
        .to_string();
    assert!(err.contains("mode=plan") && err.contains("forbidRecursion=true"));
    let mut bad_submit = make_submit("preview", "Ortu", "goal-ok", "k1");
    bad_submit["raw_path"] = json!("/etc/passwd");
    assert!(validate_synoe_submit_whitelist(&bad_submit).is_err());
    assert!(
        TrustedServiceRegistry::load_from_host_json_file(Path::new("/home/u/.codex/cfg.json"))
            .is_err()
    );

    let tmp = TempDir::new().unwrap();
    let empty_host = SynoeMasterHost::open(tmp.path(), TrustedServiceRegistry::default()).unwrap();
    assert_eq!(empty_host.status().missing_integrations.len(), 6);
    empty_host.shutdown();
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
    assert_eq!(parsed["missing_integrations"].as_array().unwrap().len(), 6);

    let (dup_st, _) = http_req(
        addr,
        Method::POST,
        "/v1/synoe/master/recovery/confirm",
        Some(r#"{"confirmed_by":"a","confirmed_by":"b"}"#),
    )
    .await;
    assert_eq!(dup_st, StatusCode::BAD_REQUEST);
    let (trav_st, _) = http_req(
        addr,
        Method::GET,
        "/v1/synoe/master/events?run_id=../../escape&since_seq=0",
        None,
    )
    .await;
    assert_eq!(trav_st, StatusCode::BAD_REQUEST);
    let (unk_st, _) = http_req(
        addr,
        Method::POST,
        "/v1/synoe/master/recovery/confirm",
        Some(r#"{"confirmed_by":"op","unexpected_field":1}"#),
    )
    .await;
    assert_eq!(unk_st, StatusCode::BAD_REQUEST);
    server.shutdown();
}

#[test]
fn regression_b1_b3_b5_b6_guards() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();

    // B1: DispatchUnknown blocks retry (same or different idempotency_key), no double reservation.
    let reg_unk = make_registry(tmp.path(), "Ortu", &repo_root, "dispatch_unknown");
    let host_unk = SynoeMasterHost::open(tmp.path(), reg_unk).unwrap();
    intake(&host_unk, "Ortu", "goal-b1", "run_b101", RunSource::Fixture);
    let first = host_unk
        .commit_and_dispatch(
            "run_b101",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-b1", "b1.k1"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("b1"),
                estimated_tokens: 500,
            },
            1000,
        )
        .unwrap();
    assert_eq!(first.control_state, ControlState::PausedReconciliation);
    for key in ["b1.k1", "b1.k2"] {
        let retry = host_unk.commit_and_dispatch(
            "run_b101",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-b1", key),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("b1 retry"),
                estimated_tokens: 500,
            },
            1001,
        );
        assert!(matches!(retry, Err(MasterError::Blocked(_))));
    }
    assert_eq!(
        host_unk.get_run("run_b101").unwrap().budget.reserved_tokens,
        500
    );
    // B2: store rejects path traversal run_id.
    assert!(host_unk.events_since("../../escape", 0).is_err());
    host_unk.shutdown();

    // B3: Unauthorized write_ids / mismatched project rejected; lost lease blocks mutations.
    let tmp3 = TempDir::new().unwrap();
    let repo3 = tmp3.path().join("repo-ortu");
    fs::create_dir_all(&repo3).unwrap();
    let reg3 = make_registry(tmp3.path(), "Ortu", &repo3, "ok");
    let host3 = SynoeMasterHost::open(tmp3.path(), reg3).unwrap();
    let r3 = intake(&host3, "Ortu", "goal-b3", "run_b301", RunSource::Fixture);
    let mut bad_write = make_submit("preview", "Ortu", "goal-b3", "b3.k1");
    bad_write["write_ids"] = json!(["w_forbidden"]);
    let bad_res = host3.preview_plan(
        "run_b301",
        PlanPreviewRequest {
            source_ref: "src1".into(),
            scope_ref: "scope1".into(),
            budget_ref: "budget1".into(),
            pool_ref: "pool1".into(),
            cohort_ref: "cohort1".into(),
            model_lock: None,
            query: "q".into(),
            submit_preview: bad_write,
        },
        1001,
    );
    assert!(matches!(bad_res, Err(MasterError::Unauthorized(_))));
    let mut bad_proj = make_submit("preview", "OtherRepo", "goal-b3", "b3.k2");
    bad_proj["write_ids"] = json!(["w1"]);
    let bad_proj_res = host3.preview_plan(
        "run_b301",
        PlanPreviewRequest {
            source_ref: "src1".into(),
            scope_ref: "scope1".into(),
            budget_ref: "budget1".into(),
            pool_ref: "pool1".into(),
            cohort_ref: "cohort1".into(),
            model_lock: None,
            query: "q".into(),
            submit_preview: bad_proj,
        },
        1002,
    );
    assert!(matches!(bad_proj_res, Err(MasterError::Conflict(_))));
    host3
        .store()
        .acquire_or_takeover_lease("run_b301", "other-owner", true, 1003)
        .unwrap();
    let lost_bind = host3.bind_candidate(
        "run_b301",
        BindCandidateRequest {
            binding: r3.binding.clone(),
            candidate_sha256: CAND_A.into(),
            diff_summary: "d".into(),
            main_repo_clean: true,
            rollback_ref: BASE_COMMIT.into(),
            unverified_boundaries: vec![],
            worktree_isolated: true,
        },
        1004,
    );
    assert!(matches!(lost_bind, Err(MasterError::Conflict(_))));
    host3.shutdown();

    // B5: External synoe_watch seq=1 appends cleanly after local intake_goal event (source_seq=0).
    let tmp5 = TempDir::new().unwrap();
    let repo5 = tmp5.path().join("repo-ortu");
    fs::create_dir_all(&repo5).unwrap();
    let reg5 = make_registry(tmp5.path(), "Ortu", &repo5, "watch_seq1");
    let host5 = SynoeMasterHost::open(tmp5.path(), reg5).unwrap();
    intake(&host5, "Ortu", "goal-b5", "run_b501", RunSource::Fixture);
    host5.poll_run("run_b501", 1002).unwrap();
    assert_eq!(
        host5.store().quarantined_events("run_b501").unwrap().len(),
        0
    );
    assert_eq!(
        host5
            .store()
            .snapshot()
            .watch_cursors
            .get("run_b501")
            .copied(),
        Some(1)
    );
    assert_eq!(host5.events_since("run_b501", 0).unwrap().len(), 2);
    host5.shutdown();

    // B6(a): External without return channel + unknown budget still emits LocalRemediationOrder.
    let tmp6 = TempDir::new().unwrap();
    let repo6 = tmp6.path().join("repo-ortu");
    fs::create_dir_all(&repo6).unwrap();
    let reg6 = make_registry(tmp6.path(), "Ortu", &repo6, "remediate_same");
    let host6 = SynoeMasterHost::open(tmp6.path(), reg6).unwrap();
    let mut unk_budget = make_budget(None, 9_000_000_000);
    unk_budget.unknown_cost_present = true;
    let ext_r = host6
        .intake_goal(
            IntakeGoalRequest {
                project: "Ortu".into(),
                goal_id: "goal-b6e".into(),
                run_id: "run_b601".into(),
                baseline_commit: BASE_COMMIT.into(),
                source: RunSource::External,
                goal_summary: "ext unknown budget".into(),
                acceptance_criteria: vec![
                    json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
                ],
                budget: unk_budget,
                worktree_isolated: true,
            },
            1000,
        )
        .unwrap();
    let ext_b = host6
        .bind_candidate(
            "run_b601",
            BindCandidateRequest {
                binding: ext_r.binding.clone(),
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
    let ext_res = host6
        .run_preaccept_and_remediate("run_b601", make_preaccept_req(), 1002)
        .unwrap();
    assert!(ext_res.remediation_order.is_some());
    // B6(b): Invalid credential_ref rejected.
    let bad_cred = host6.record_independent_verdict(
        "run_b601",
        IndependentVerdict {
            binding: ext_b.binding.clone(),
            reviewer_id: "lydi-verifier-prod".into(),
            credential_ref: "../bad".into(),
            approved: true,
            observation_gaps: 0,
            issued_at_sec: 1003,
            summary: "bad".into(),
        },
        1003,
    );
    assert!(matches!(bad_cred, Err(MasterError::InvalidInput(_))));
    host6.shutdown();

    // B6(c): Terminal Axon response omitting tokens_used marks unknown_cost_present=true.
    let tmp6c = TempDir::new().unwrap();
    let repo6c = tmp6c.path().join("repo-ortu");
    fs::create_dir_all(&repo6c).unwrap();
    let reg6c = make_registry(tmp6c.path(), "Ortu", &repo6c, "no_tokens");
    let host6c = SynoeMasterHost::open(tmp6c.path(), reg6c).unwrap();
    intake(&host6c, "Ortu", "goal-b6c", "run_b602", RunSource::Fixture);
    host6c
        .commit_and_dispatch(
            "run_b602",
            SubmitAndDispatchRequest {
                submit_commit: make_submit("commit", "Ortu", "goal-b6c", "b6c.k1"),
                policy_ref: "pol1".into(),
                axon_phase_intent: make_phase_intent("no tokens"),
                estimated_tokens: 100,
            },
            1000,
        )
        .unwrap();
    let done = host6c.poll_run("run_b602", 1001).unwrap();
    assert_eq!(done.control_state, ControlState::CompletedUnverified);
    assert!(done.budget.unknown_cost_present);
    assert!(!done.budget.unknown_items.is_empty());
    host6c.shutdown();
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
    let repo_root = args.get(4).map(String::as_str).unwrap_or("");
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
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
                "{\"tools\":[{\"name\":\"synoe_status\"},{\"name\":\"synoe_context\"},{\"name\":\"synoe_trace\"},{\"name\":\"synoe_watch\"},{\"name\":\"synoe_review\"},{\"name\":\"synoe_submit\"},{\"name\":\"claim\"},{\"name\":\"observe\"},{\"name\":\"inbox_since\"}]}".to_string()
            } else {
                "{\"tools\":[{\"name\":\"axon_phase\"},{\"name\":\"axon_job_status\"},{\"name\":\"axon_status\"}]}".to_string()
            }
        } else if method == "tools/call" {
            let tool = extract_str(trimmed, "name").unwrap_or_default();
            let text = handle_tool(kind, &tool, tag, repo_root, trimmed);
            if text == "__EXIT__" { return; }
            let escaped = escape_json(&text);
            if tool == "axon_job_status" && tag == "poll_fail" {
                format!("{{\"isError\":true,\"content\":[{{\"type\":\"text\",\"text\":\"timeout\"}}]}}")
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

fn handle_tool(kind: &str, tool: &str, tag: &str, repo_root: &str, raw: &str) -> String {
    match (kind, tool) {
        ("gov", "synoe_submit") => "{\"queued\":false,\"run_id\":\"run_demo01\"}".to_string(),
        ("gov", "claim") => "{\"claim_ref\":\"claim_01\",\"phase_ref\":\"phase_01\",\"state\":\"claimed\"}".to_string(),
        ("gov", "observe") => {
            let _ = fs::write(env::current_dir().unwrap().join("observe_log.txt"), raw);
            "{\"stored\":true,\"seq\":1,\"state\":\"observed\"}".to_string()
        }
        ("gov", "synoe_watch") => {
            if tag == "watch_seq1" {
                "{\"events\":[{\"binding\":{\"project\":\"Ortu\",\"goal_id\":\"goal-b5\",\"run_id\":\"run_b501\",\"attempt_id\":\"att_01\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":null},\"seq\":1,\"event_id\":\"ev_watch_1\",\"event_type\":\"watch.started\"}]}".to_string()
            } else {
                "{\"events\":[]}".to_string()
            }
        }
        ("gov", "inbox_since") => "{\"op\":\"inbox_since\",\"status\":\"ok\",\"output\":{\"items\":[{\"binding\":{\"project\":\"Ortu\",\"goal_id\":\"goal-ext-9\",\"run_id\":\"run_ext9\",\"attempt_id\":\"att_01\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":null},\"event_id\":\"inb_1\",\"kind\":\"external.submitted\",\"manifest_sha256\":null,\"review_ref\":null,\"state\":\"pending\"}],\"next_cursor\":1,\"has_more\":false},\"errors\":[]}".to_string(),
        ("axon", "axon_status") => format!("{{\"repoAuthorized\":true,\"repoRoot\":\"{}\"}}", escape_json(repo_root)),
        ("axon", "axon_phase") => {
            if tag == "dispatch_unknown" { "__EXIT__".to_string() }
            else { "{\"job_id\":\"axon_job_secret_99\",\"status\":\"accepted\"}".to_string() }
        }
        ("axon", "axon_job_status") => {
            if tag == "no_tokens" {
                "{\"terminal\":true,\"status\":\"terminal\"}".to_string()
            } else {
                "{\"terminal\":true,\"tokens_used\":800,\"status\":\"terminal\"}".to_string()
            }
        }
        _ => "{}".to_string(),
    }
}

fn escape_json(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn extract_str(s: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let start = s.find(&pat)? + pat.len();
    let rest = s[start..].trim_start();
    if !rest.starts_with('"') { return None; }
    let inner = &rest[1..];
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() { out.push(n); }
        } else if c == '"' { return Some(out); }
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
            '}' => {
                depth -= 1;
                if depth == 0 { return rest[..=i].to_string(); }
            }
            _ => {}
        }
    }
    "null".to_string()
}
"#;
