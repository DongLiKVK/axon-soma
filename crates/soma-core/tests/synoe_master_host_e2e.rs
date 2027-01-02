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
    AxonHandoffOutcome, BindCandidateRequest, ControlState, EventIngestOutcome, ExecutionState,
    HardBudgetSpec, IndependentVerdict, IntakeGoalRequest, LateReceiptRequest,
    LineJsonServiceConfig, MasterError, MasterRunRecord, PlanPreviewRequest, PreacceptRequest,
    ProjectAuthBinding, RunBinding, RunSource, ServiceEndpointConfig, SubmitAndDispatchRequest,
    SynoeMasterHost, TrustedServiceRegistry, compute_canonical_utf8_sha256,
    compute_root_fingerprint, map_phase_intent_to_schema, parse_axon_handoff_receipt,
    parse_strict_json, select_auto_plan_schema, validate_axon_phase_intent, validate_binding_match,
    validate_goal_id, validate_ref_id, validate_review_ref, validate_run_id, validate_sha256_hex,
    validate_synoe_submit_whitelist, verify_axon_status_binding, verify_immutable_handoff,
};
use soma_core::{BridgeConfig, BridgeServerConfig, SessionBridge, start_bridge_server};
use tempfile::TempDir;
use tokio::net::TcpStream;

const BASE_COMMIT: &str = "1111111111111111111111111111111111111111";
const CAND_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CAND_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SUBMIT_RUN_ID: &str = "run_sub01aabbccdd11223344";
const PREVIEW_REQ_SHA: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const VERIFY_SHA: &str = "8888888888888888888888888888888888888888888888888888888888888888";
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
        let dir = std::env::temp_dir().join("soma_master_host_fixture_v3");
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

fn write_immutable_handoff(
    watch_root: &Path,
    project: &str,
    goal_id: &str,
    submit_run_id: &str,
    isolation: &str,
    writable_files: Vec<&str>,
) -> String {
    let dir = watch_root.join(submit_run_id);
    fs::create_dir_all(&dir).unwrap();
    let doc = json!({
        "schema": "synoe.handoff-payload/1",
        "project": project,
        "goal_id": goal_id,
        "run_id": submit_run_id,
        "payload": {
            "mode": "plan",
            "goal": "Implement bounded status filter",
            "acceptanceCriteria": ["C1 filter works", "C2 default unchanged"],
            "contextFiles": ["README.md"],
            "writableFiles": writable_files,
            "isolation": isolation,
            "maxCostTier": "free_pool",
            "maxTotalTokens": 5000,
            "maxRetries": 0,
            "recursiveDispatch": false,
            "stopConditions": ["budget_exhausted"],
        },
        "summary_meta": {
            "request_sha256": PREVIEW_REQ_SHA,
            "base_head": BASE_COMMIT,
            "write_count": writable_files.len(),
        },
    });
    let bytes = serde_json::to_vec(&doc).unwrap();
    let sha = sha256_hex(&bytes);
    fs::write(dir.join("handoff.json"), bytes).unwrap();
    format!("phase_{}", &sha[..24])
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

#[allow(clippy::too_many_arguments)]
fn write_recon_file(
    dir: &Path,
    name: &str,
    binding: &RunBinding,
    event_id: &str,
    tokens: u64,
    cost: u64,
    resolved: &[&str],
    complete: bool,
    simulated: bool,
) -> PathBuf {
    let path = dir.join(name);
    let doc = json!({
        "schema": "synoe.cost-reconciliation/1",
        "issuer_id": "meter-trusted-01",
        "simulated": simulated,
        "binding": {
            "project": binding.project,
            "goal_id": binding.goal_id,
            "run_id": binding.run_id,
            "attempt_id": binding.attempt_id,
            "epoch": binding.epoch,
            "baseline_commit": binding.baseline_commit,
            "candidate_sha256": binding.candidate_sha256,
        },
        "event_id": event_id,
        "tokens_delta": tokens,
        "cost_micros_delta": cost,
        "issued_at_sec": 1002,
        "expires_at_sec": 9_000_000_000u64,
        "resolved_unknown_items": resolved,
        "reconciliation_complete": complete,
    });
    fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    path
}

fn make_registry(
    work_dir: &Path,
    project: &str,
    repo_root: &Path,
    mode_tag: &str,
    goal_id: &str,
    run_id: &str,
) -> TrustedServiceRegistry {
    let exe = fixture_bin().to_string_lossy().into_owned();
    let fp = compute_root_fingerprint(repo_root, None).unwrap();
    let watch_root = work_dir.join("watch_root");
    let obs_dir = work_dir.join("obs_dir");
    let phase_ref = write_immutable_handoff(
        &watch_root,
        project,
        goal_id,
        SUBMIT_RUN_ID,
        "worktree",
        vec!["src/lib.rs"],
    );
    let handoff = LineJsonServiceConfig {
        service_id: "gov_handoff".into(),
        command: exe.clone(),
        args: vec!["handoff".into(), project.into(), mode_tag.into(), phase_ref],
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
            handoff_watch_root: Some(watch_root),
            observation_dir: Some(obs_dir),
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
            goal_id.into(),
            run_id.into(),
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
        trusted_meter_sources: BTreeSet::from(["meter-trusted-01".into()]),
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
    let mut reg = make_registry(
        tmp.path(),
        "Ortu",
        &repo_root,
        "ok",
        "goal-demo-01",
        "run_demo01",
    );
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
    assert_eq!(previewed.request_sha256.as_deref(), Some(PREVIEW_REQ_SHA));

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
    assert_eq!(dispatched.submit_run_id.as_deref(), Some(SUBMIT_RUN_ID));
    assert_eq!(dispatched.next_observe_seq, 2);
    assert_eq!(
        dispatched.external_job_id.as_deref(),
        Some("axon_job_secret_99")
    );

    // Verify real synoe.observation/1 artifact persisted AND observe used submit_run_id + source_seq=1.
    let obs_artifact = tmp
        .path()
        .join("obs_dir")
        .join(format!("obs_{SUBMIT_RUN_ID}_1.json"));
    assert!(obs_artifact.exists(), "observation artifact missing");
    let obs_log = fs::read_to_string(tmp.path().join("observe_log.txt")).unwrap_or_default();
    assert!(
        !obs_log.contains("axon_job_secret_99"),
        "private job_id leaked!"
    );
    assert!(obs_log.contains("\"source_seq\":1"));
    assert!(obs_log.contains(SUBMIT_RUN_ID));

    let polled = host.poll_run("run_demo01", 1003).unwrap();
    assert_eq!(polled.control_state, ControlState::CompletedUnverified);
    assert_eq!(polled.execution_state, ExecutionState::ExecutionTerminal);
    assert_eq!(polled.budget.spent_tokens, 800);

    // Double poll does NOT bump spent_tokens.
    assert_eq!(
        host.poll_run("run_demo01", 1004)
            .unwrap()
            .budget
            .spent_tokens,
        800
    );

    let p1 = host.poll_inbox(50, 1004).unwrap();
    assert_eq!(p1.new_notifications, 1);
    assert_eq!(host.poll_inbox(50, 1005).unwrap().new_notifications, 0);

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
    host.run_preaccept_and_remediate("run_demo01", make_preaccept_req(), 1007)
        .unwrap();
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
                summary: "verified".into(),
            },
            1009,
        )
        .unwrap();
    assert_eq!(decided.control_state, ControlState::AwaitingMasterDecision);
    assert!(!decided.decision_packet.as_ref().unwrap().auto_merge);
    assert_no_merged_status(&serde_json::to_string(&decided).unwrap());
    host.shutdown();
}

#[test]
fn regression_att03_group1_unknown_cost_reconciliation() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo).unwrap();
    let mut reg = make_registry(tmp.path(), "Ortu", &repo, "ok", "goal-g1", "run_g101");
    let empty_obj = tmp.path().join("empty.json");
    fs::write(&empty_obj, "{}").unwrap();
    let other_run_f = write_recon_file(
        tmp.path(),
        "other_run.json",
        &RunBinding {
            project: "Ortu".into(),
            goal_id: "goal-other".into(),
            run_id: "run_other01".into(),
            attempt_id: "att_01".into(),
            epoch: 1,
            baseline_commit: BASE_COMMIT.into(),
            candidate_sha256: None,
        },
        "ev_other",
        0,
        0,
        &["pending1"],
        true,
        false,
    );
    let b_g1 = RunBinding {
        project: "Ortu".into(),
        goal_id: "goal-g1".into(),
        run_id: "run_g101".into(),
        attempt_id: "att_01".into(),
        epoch: 1,
        baseline_commit: BASE_COMMIT.into(),
        candidate_sha256: None,
    };
    let part_f = write_recon_file(
        tmp.path(),
        "part.json",
        &b_g1,
        "ev_part",
        10,
        5,
        &["pending1"],
        false,
        false,
    );
    let full_f = write_recon_file(
        tmp.path(),
        "full.json",
        &b_g1,
        "ev_full",
        15,
        7,
        &["pending2"],
        true,
        false,
    );
    let sim_f = write_recon_file(
        tmp.path(),
        "sim.json",
        &RunBinding {
            goal_id: "goal-live".into(),
            run_id: "run_live01".into(),
            ..b_g1.clone()
        },
        "ev_sim",
        0,
        0,
        &["pending1"],
        true,
        true,
    );
    for (k, p) in [
        ("empty_ref", &empty_obj),
        ("other_ref", &other_run_f),
        ("part_ref", &part_f),
        ("full_ref", &full_f),
        ("sim_ref", &sim_f),
    ] {
        reg.ref_catalog
            .insert(k.into(), p.to_string_lossy().into_owned());
    }

    let host = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    // Case A: empty unknown_items + unknown_cost_present=true + no evidence MUST stay paused.
    let mut ba = make_budget(Some(2000), 9_000_000_000);
    ba.unknown_cost_present = true;
    host.intake_goal(
        IntakeGoalRequest {
            project: "Ortu".into(),
            goal_id: "goal-g1e".into(),
            run_id: "run_g100".into(),
            baseline_commit: BASE_COMMIT.into(),
            source: RunSource::Fixture,
            goal_summary: "empty list".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: ba,
            worktree_isolated: true,
        },
        1000,
    )
    .unwrap();
    let after_a = host
        .reconcile_late_receipt(
            "run_g100",
            LateReceiptRequest {
                event_id: "ev_a".into(),
                tokens_delta: 0,
                cost_micros_delta: 0,
                resolved_unknown_items: vec![],
                evidence_ref: None,
            },
            1002,
        )
        .unwrap();
    assert!(after_a.budget.unknown_cost_present);
    assert!(after_a.budget.check_continuable(1003, 1).is_err());

    // Case B/C/D: pending1 & pending2; no ref, `{}`, other-run artifact all rejected with zero side effects.
    let mut bp = make_budget(Some(2000), 9_000_000_000);
    bp.unknown_cost_present = true;
    bp.unknown_items = vec!["pending1".into(), "pending2".into()];
    host.intake_goal(
        IntakeGoalRequest {
            project: "Ortu".into(),
            goal_id: "goal-g1".into(),
            run_id: "run_g101".into(),
            baseline_commit: BASE_COMMIT.into(),
            source: RunSource::Fixture,
            goal_summary: "pending".into(),
            acceptance_criteria: vec![
                json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
            ],
            budget: bp,
            worktree_isolated: true,
        },
        1000,
    )
    .unwrap();
    assert!(matches!(
        host.reconcile_late_receipt(
            "run_g101",
            LateReceiptRequest {
                event_id: "e1".into(),
                tokens_delta: 0,
                cost_micros_delta: 0,
                resolved_unknown_items: vec!["pending1".into()],
                evidence_ref: None
            },
            1003
        ),
        Err(MasterError::Blocked(_))
    ));
    assert!(matches!(
        host.reconcile_late_receipt(
            "run_g101",
            LateReceiptRequest {
                event_id: "e2".into(),
                tokens_delta: 0,
                cost_micros_delta: 0,
                resolved_unknown_items: vec!["pending1".into()],
                evidence_ref: Some("empty_ref".into())
            },
            1003
        ),
        Err(MasterError::Unauthorized(_))
    ));
    assert!(matches!(
        host.reconcile_late_receipt(
            "run_g101",
            LateReceiptRequest {
                event_id: "e3".into(),
                tokens_delta: 0,
                cost_micros_delta: 0,
                resolved_unknown_items: vec!["pending1".into()],
                evidence_ref: Some("other_ref".into())
            },
            1003
        ),
        Err(MasterError::Conflict(_))
    ));
    assert_eq!(
        host.get_run("run_g101").unwrap().budget.unknown_items.len(),
        2
    );

    // Partial resolution clears ONLY pending1, keeps unknown_cost_present=true.
    let part = host
        .reconcile_late_receipt(
            "run_g101",
            LateReceiptRequest {
                event_id: "ev_part".into(),
                tokens_delta: 10,
                cost_micros_delta: 5,
                resolved_unknown_items: vec!["pending1".into()],
                evidence_ref: Some("part_ref".into()),
            },
            1004,
        )
        .unwrap();
    assert_eq!(part.budget.unknown_items, vec!["pending2"]);
    assert!(part.budget.unknown_cost_present);

    // Restart preserves state; replay of ev_part does not double count; complete clears flag.
    host.shutdown();
    let reopened = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    let replay = reopened
        .reconcile_late_receipt(
            "run_g101",
            LateReceiptRequest {
                event_id: "ev_part".into(),
                tokens_delta: 10,
                cost_micros_delta: 5,
                resolved_unknown_items: vec!["pending1".into()],
                evidence_ref: Some("part_ref".into()),
            },
            1005,
        )
        .unwrap();
    assert_eq!(replay.budget.spent_tokens, 10);
    let full = reopened
        .reconcile_late_receipt(
            "run_g101",
            LateReceiptRequest {
                event_id: "ev_full".into(),
                tokens_delta: 15,
                cost_micros_delta: 7,
                resolved_unknown_items: vec!["pending2".into()],
                evidence_ref: Some("full_ref".into()),
            },
            1006,
        )
        .unwrap();
    assert!(full.budget.unknown_items.is_empty());
    assert!(!full.budget.unknown_cost_present);
    assert_eq!(full.budget.spent_tokens, 25);

    // simulated=true rejected on SynoeLive run.
    assert!(reopened.status().reopen_readonly);
    reopened.confirm_reopen("op-1", None, 1006).unwrap();
    assert!(!reopened.status().reopen_readonly);
    let mut bl = make_budget(Some(2000), 9_000_000_000);
    bl.unknown_cost_present = true;
    bl.unknown_items = vec!["pending1".into()];
    reopened
        .intake_goal(
            IntakeGoalRequest {
                project: "Ortu".into(),
                goal_id: "goal-live".into(),
                run_id: "run_live01".into(),
                baseline_commit: BASE_COMMIT.into(),
                source: RunSource::SynoeLive,
                goal_summary: "live".into(),
                acceptance_criteria: vec![
                    json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"}),
                ],
                budget: bl,
                worktree_isolated: true,
            },
            1000,
        )
        .unwrap();
    assert!(matches!(
        reopened.reconcile_late_receipt(
            "run_live01",
            LateReceiptRequest {
                event_id: "ev_sim".into(),
                tokens_delta: 0,
                cost_micros_delta: 0,
                resolved_unknown_items: vec!["pending1".into()],
                evidence_ref: Some("sim_ref".into())
            },
            1007
        ),
        Err(MasterError::Unauthorized(_))
    ));
    reopened.shutdown();
}

#[test]
fn regression_att03_group2_inbox_v2_quarantine_and_catch_up() {
    let rev_v2 = format!("rev:demo-snap-222222222222:{VERIFY_SHA}");
    assert!(validate_ref_id(&rev_v2).is_err()); // Generic ref_id MUST keep rejecting ':'!
    assert!(validate_review_ref(&rev_v2, Some("synoe.inbox-since/2"), false).is_ok());
    assert!(validate_review_ref("rev:bad..snap:0000", Some("synoe.inbox-since/2"), false).is_err());

    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-demo");
    let repo_b = tmp.path().join("repo-example");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    let exe = fixture_bin().to_string_lossy().into_owned();
    let mut reg = make_registry(
        tmp.path(),
        "Demo",
        &repo_a,
        "inbox_v2_demo",
        "goal-example",
        "run_example",
    );
    reg.authorized_projects.insert(
        "Example".into(),
        ProjectAuthBinding {
            repo_root: repo_b,
            baseline_commit: BASE_COMMIT.into(),
            allowed_context_ids: BTreeSet::from(["ctx1".into()]),
            allowed_write_ids: BTreeSet::from(["w1".into()]),
            has_return_channel: false,
            governance_handoff: Some(LineJsonServiceConfig {
                service_id: "gov_handoff_example".into(),
                command: exe,
                args: vec![
                    "handoff".into(),
                    "Example".into(),
                    "inbox_v2_example".into(),
                    "phase_0".into(),
                ],
                env_keys: vec![],
                work_dir: tmp.path().to_path_buf(),
                timeout_ms: 5000,
            }),
            handoff_watch_root: None,
            observation_dir: None,
        },
    );

    let h1 = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let pa = h1.poll_inbox_for_project("Demo", 10, 1000).unwrap();
    assert_eq!(pa.new_notifications, 1);
    assert_eq!(pa.quarantined_items, 2); // 1 upstream_isolated + 1 missing-manifest bad item
    drop(h1);

    let h2 = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let pb = h2.poll_inbox_for_project("Example", 10, 1001).unwrap();
    assert_eq!(pb.new_notifications, 1);
    drop(h2);

    let h3 = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    let notifs = h3.list_notifications();
    assert_eq!(notifs.len(), 2);
    assert!(notifs.iter().any(|n| n.binding.project == "Demo"
        && n.review_stage.as_deref() == Some("awaiting_independent_review")));
    assert!(
        notifs.iter().any(|n| n.binding.project == "Example"
            && n.review_stage.as_deref() == Some("needs_evidence"))
    );
    // Safe catch-up read from cursor 0 creates 0 duplicates.
    let cu = h3.catch_up_inbox_once(Some("Demo"), 0, 10, 1002).unwrap();
    assert_eq!(cu.new_notifications, 0);
    assert_eq!(
        h3.reinspect_quarantined_inbox(Some("Demo"), 1003).unwrap(),
        0
    );
    assert_eq!(h3.status().quarantined_inbox_count, 2);
    h3.shutdown();
}

#[test]
fn regression_att03_group3_readonly_handoff_and_empty_op_error() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo).unwrap();
    let mut reg = make_registry(tmp.path(), "Ortu", &repo, "ok", "goal-ro", "run_ro01");
    let ro_phase = write_immutable_handoff(
        &tmp.path().join("watch_root"),
        "Ortu",
        "goal-ro",
        SUBMIT_RUN_ID,
        "read_only",
        vec![],
    );
    reg.governance_handoff.as_mut().unwrap().args[3] = ro_phase.clone();
    reg.authorized_projects
        .get_mut("Ortu")
        .unwrap()
        .governance_handoff
        .as_mut()
        .unwrap()
        .args[3] = ro_phase;
    let host = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    intake(&host, "Ortu", "goal-ro", "run_ro01", RunSource::Fixture);
    host.preview_plan(
        "run_ro01",
        make_preview_req("Ortu", "goal-ro", "ro.1"),
        1001,
    )
    .unwrap();
    // Phase intent requesting writableFiles on read_only handoff MUST stop before dispatch!
    let err = host.commit_and_dispatch(
        "run_ro01",
        SubmitAndDispatchRequest {
            submit_commit: make_submit("commit", "Ortu", "goal-ro", "ro.1"),
            policy_ref: "pol1".into(),
            axon_phase_intent: make_phase_intent("tries to write"),
            estimated_tokens: 100,
        },
        1002,
    );
    assert!(matches!(err, Err(MasterError::Blocked(_))));
    assert!(err.unwrap_err().to_string().contains("read_only"));

    // Replaced/tampered handoff.json rejected by full SHA-256 prefix check!
    let run = host.get_run("run_ro01").unwrap();
    let bad_ver = verify_immutable_handoff(
        &TrustedServiceRegistry::default(),
        &run,
        SUBMIT_RUN_ID,
        PREVIEW_REQ_SHA,
        "phase_deadbeef",
        &make_phase_intent("x"),
    );
    assert!(bad_ver.is_err());

    // Empty-op error response preserves original error diagnostic!
    let tmp_e = TempDir::new().unwrap();
    let repo_e = tmp_e.path().join("repo-ortu");
    fs::create_dir_all(&repo_e).unwrap();
    let reg_e = make_registry(
        tmp_e.path(),
        "Ortu",
        &repo_e,
        "empty_op_err",
        "goal-eo",
        "run_eo01",
    );
    let host_e = SynoeMasterHost::open(tmp_e.path(), reg_e).unwrap();
    intake(&host_e, "Ortu", "goal-eo", "run_eo01", RunSource::Fixture);
    let eo_err = host_e
        .preview_plan(
            "run_eo01",
            make_preview_req("Ortu", "goal-eo", "eo.1"),
            1001,
        )
        .unwrap_err();
    assert!(eo_err.to_string().contains("real_backend_error_code"));
    host_e.shutdown();
    host.shutdown();
}

#[test]
fn regression_att03_group4_axon_checked_phase_and_handoff_receipts() {
    // Pure canonical UTF-8 byte fingerprint test (no case folding / no prefix stripping).
    let win_canon = r"\\?\D:\Sandbox\Demo";
    assert_eq!(
        compute_canonical_utf8_sha256(win_canon),
        sha256_hex(win_canon.as_bytes())
    );

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo-demo");
    fs::create_dir_all(&repo).unwrap();
    let fp = compute_root_fingerprint(&repo, None).unwrap();

    // Dynamic oneOf branch selection (picks index 1 auto-plan, ignores tasks & loop).
    let oneof_schema = json!({
        "type": "object",
        "oneOf": [
            { "type": "object", "required": ["tasks"], "properties": { "tasks": {"type":"array"} } },
            {
                "type": "object", "additionalProperties": false,
                "required": ["goal", "acceptanceCriteria"],
                "properties": {
                    "mode": {"type":"string", "enum":["plan"]},
                    "goal": {"type":"string"},
                    "acceptanceCriteria": {"type":"array"},
                    "contextFiles": {"type":"array"},
                    "writableFiles": {"type":"array"},
                    "stopConditions": {"type":"array"},
                    "maxTotalTokens": {"type":"integer"},
                    "requireHardTokenCap": {"type":"boolean"},
                    "phaseId": {"type":"string"}
                }
            },
            { "type": "object", "required": ["mode", "goal", "acceptanceCriteria"], "properties": { "mode": {"type":"string", "enum":["loop"]}, "goal": {"type":"string"}, "acceptanceCriteria": {"type":"array"} } }
        ]
    });
    assert!(
        select_auto_plan_schema(&oneof_schema).unwrap()["properties"]
            .get("phaseId")
            .is_some()
    );

    // Read-only sample (writerEnabled=false, hardTokenCapGuaranteed=false) MUST hard-reject!
    let status_ro = json!({
        "sessionBinding": {
            "project": "Demo", "rootFingerprint": fp, "currentHead": BASE_COMMIT,
            "headDrifted": false, "authExpired": false, "writerEnabled": false,
            "worktreeOnly": true, "allowRecursion": false, "maxCostTier": "free_pool",
            "canonicalRootVerified": true, "gitRootVerified": true, "isUmbrellaRoot": false
        },
        "capabilities": {
            "contractVersion": "axon.checked.phase/1",
            "limits": { "hardTokenCapGuaranteed": false },
            "phaseFieldMap": { "goalId": "phaseId" },
            "unsupportedFields": ["repoRoot"]
        }
    });
    let sb_ro = verify_axon_status_binding(&status_ro, "Demo", &repo, BASE_COMMIT).unwrap();
    assert!(matches!(
        map_phase_intent_to_schema(&make_phase_intent("g"), Some(&oneof_schema), &sb_ro),
        Err(MasterError::Blocked(_))
    ));

    // Synthetic capable status maps losslessly (goalId -> phaseId, top-level maxTotalTokens + requireHardTokenCap).
    let mut status_ok = status_ro.clone();
    status_ok["sessionBinding"]["writerEnabled"] = json!(true);
    status_ok["capabilities"]["limits"]["hardTokenCapGuaranteed"] = json!(true);
    let sb_ok = verify_axon_status_binding(&status_ok, "Demo", &repo, BASE_COMMIT).unwrap();
    let mut intent = make_phase_intent("filter");
    intent["goalId"] = json!("goal-mapped-1");
    let mapped = map_phase_intent_to_schema(&intent, Some(&oneof_schema), &sb_ok).unwrap();
    assert_eq!(mapped["phaseId"], "goal-mapped-1");
    assert_eq!(mapped["maxTotalTokens"], 5000);
    assert_eq!(mapped["requireHardTokenCap"], true);
    assert!(mapped.get("hardBudget").is_none());

    // ALL 6 axon.handoff/1 parser outcomes!
    let b = RunBinding {
        project: "Demo".into(),
        goal_id: "goal-ex".into(),
        run_id: "run_ex01".into(),
        attempt_id: "att_02".into(),
        epoch: 1,
        baseline_commit: BASE_COMMIT.into(),
        candidate_sha256: None,
    };
    let make_receipt = |status: &str,
                        job_id: Value,
                        path: &str,
                        state: &str,
                        acc: &str,
                        degraded: bool,
                        floor: u64,
                        complete: bool,
                        cost_known: bool,
                        reason: Value| {
        json!({
            "status": status, "jobId": job_id, "executionPath": path,
            "reconciliation": { "executionPath": path, "jobId": job_id, "acceptanceState": acc, "observationDegraded": degraded },
            "synoeProjection": {
                "schemaVersion": "axon.handoff/1",
                "binding": { "project": "Demo", "goalId": "goal-ex", "runId": "run_ex01", "attemptId": "att_02", "epoch": 1, "baselineCommit": BASE_COMMIT, "rootFingerprint": fp },
                "state": state,
                "reconciliation": { "executionPath": path, "jobId": job_id, "acceptanceState": acc, "observationDegraded": degraded },
                "executor": { "workerModels": ["fixture"] },
                "usage": { "knownSpentFloor": floor, "reservedTokens": 0, "usageComplete": complete, "unknownReason": reason, "costKnown": cost_known },
                "autoMerged": false, "independentReviewIssued": false
            }
        })
    };
    assert!(
        matches!(parse_axon_handoff_receipt(&make_receipt("completed", Value::Null, "direct_return", "completed_unverified", "accepted", false, 37, true, false, Value::Null), &b, Some(&fp)).unwrap(), AxonHandoffOutcome::CompletedUnverified { job_id: None, meta } if meta.known_spent_floor == 37 && meta.has_unknown_cost())
    );
    assert!(
        matches!(parse_axon_handoff_receipt(&make_receipt("accepted", json!("j1"), "async", "accepted", "accepted", false, 0, false, false, json!("report_unavailable")), &b, Some(&fp)).unwrap(), AxonHandoffOutcome::Accepted { job_id, .. } if job_id == "j1")
    );
    assert!(matches!(
        parse_axon_handoff_receipt(
            &make_receipt(
                "completed_unverified",
                json!("j1"),
                "async",
                "completed_unverified",
                "accepted",
                false,
                37,
                true,
                false,
                Value::Null
            ),
            &b,
            Some(&fp)
        )
        .unwrap(),
        AxonHandoffOutcome::CompletedUnverified {
            job_id: Some(_),
            ..
        }
    ));
    assert!(matches!(
        parse_axon_handoff_receipt(
            &make_receipt(
                "failed",
                json!("j1"),
                "async",
                "failed",
                "accepted",
                false,
                37,
                true,
                false,
                Value::Null
            ),
            &b,
            Some(&fp)
        )
        .unwrap(),
        AxonHandoffOutcome::TerminalFailed { .. }
    ));
    assert!(matches!(
        parse_axon_handoff_receipt(
            &make_receipt(
                "stopped",
                json!("j1"),
                "async",
                "stopped",
                "accepted",
                false,
                37,
                true,
                false,
                Value::Null
            ),
            &b,
            Some(&fp)
        )
        .unwrap(),
        AxonHandoffOutcome::TerminalStopped { .. }
    ));
    assert!(
        matches!(parse_axon_handoff_receipt(&make_receipt("dispatch_unknown", json!("j1"), "async", "dispatch_unknown", "unknown", true, 0, false, false, json!("report_unavailable")), &b, Some(&fp)).unwrap(), AxonHandoffOutcome::DispatchUnknown { meta, .. } if meta.observation_degraded && meta.has_unknown_cost())
    );
}

#[test]
fn regression_att02_credential_artifact_and_preaccept_gate() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let mut reg = make_registry(
        tmp.path(),
        "Ortu",
        &repo_root,
        "ok",
        "goal-cred",
        "run_cred01",
    );
    for k in ["c_stale", "c_exp", "c_draft", "c_self", "c_gaps", "c_valid"] {
        reg.ref_catalog.insert(
            k.into(),
            tmp.path()
                .join(format!("{k}.json"))
                .to_string_lossy()
                .into_owned(),
        );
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
                summary: "s".into()
            },
            1012
        ),
        Err(MasterError::Blocked(_))
    ));
    host.run_preaccept_and_remediate("run_cred01", make_preaccept_req(), 1011)
        .unwrap();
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
                summary: "m".into()
            },
            1012
        ),
        Err(MasterError::Unauthorized(_))
    ));
    write_credential_file(
        tmp.path(),
        "c_stale.json",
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
                summary: "s".into()
            },
            1020
        ),
        Err(MasterError::Unauthorized(_))
    ));
    write_credential_file(
        tmp.path(),
        "c_exp.json",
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
                summary: "e".into()
            },
            1020
        ),
        Err(MasterError::Expired(_))
    ));
    write_credential_file(
        tmp.path(),
        "c_draft.json",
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
                summary: "d".into()
            },
            1020
        ),
        Err(MasterError::Unauthorized(_))
    ));
    write_credential_file(
        tmp.path(),
        "c_self.json",
        &bound.binding,
        "soma-master-test",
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
                reviewer_id: "soma-master-test".into(),
                credential_ref: "c_self".into(),
                credential_sha256: None,
                approved: true,
                observation_gaps: 0,
                issued_at_sec: 1011,
                summary: "s".into()
            },
            1020
        ),
        Err(MasterError::Unauthorized(_))
    ));
    write_credential_file(
        tmp.path(),
        "c_gaps.json",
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
                summary: "g".into()
            },
            1020
        ),
        Err(MasterError::Blocked(_))
    ));
    let (_, valid_sha) = write_credential_file(
        tmp.path(),
        "c_valid.json",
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
    assert!(
        changed.latest_preaccept.is_none()
            && changed.independent_verdict.is_none()
            && changed.decision_packet.is_none()
    );
    host.shutdown();
}

#[test]
fn negative_duplicate_click_parallel_isolation_and_reopen() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let reg = make_registry(
        tmp.path(),
        "Ortu",
        &repo_root,
        "ok",
        "goal-dup",
        "run_dup01",
    );
    let host = SynoeMasterHost::open(tmp.path(), reg.clone()).unwrap();
    let run = intake(&host, "Ortu", "goal-dup", "run_dup01", RunSource::Fixture);
    assert!(matches!(
        host.intake_goal(
            IntakeGoalRequest {
                project: "Ortu".into(),
                goal_id: "goal-dup".into(),
                run_id: "run_dup02".into(),
                baseline_commit: BASE_COMMIT.into(),
                source: RunSource::Fixture,
                goal_summary: "d".into(),
                acceptance_criteria: vec![
                    json!({"criterion_id":"C1","check_type":"test","pass_condition":"ok"})
                ],
                budget: make_budget(Some(1000), 9_000_000_000),
                worktree_isolated: true
            },
            1001
        ),
        Err(MasterError::Conflict(_))
    ));
    intake(&host, "Ortu", "goal-par-2", "run_par02", RunSource::Fixture);
    host.revoke_authorization("run_dup01", "stop", 1002)
        .unwrap();
    assert_eq!(
        host.get_run("run_par02").unwrap().control_state,
        ControlState::Accepted
    );
    let mut bad = run.binding.clone();
    bad.project = "OtherRepo".into();
    assert!(validate_binding_match(&run.binding, &bad, true).is_err());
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
    drop(host);
    let reopened = SynoeMasterHost::open(tmp.path(), reg).unwrap();
    assert!(reopened.status().reopen_readonly);
    reopened.confirm_reopen("op-1", None, 2001).unwrap();
    assert!(!reopened.status().reopen_readonly);
    reopened.shutdown();
}

#[test]
fn negative_dispatch_unknown_poll_gap_revoke_and_remediation() {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo-ortu");
    fs::create_dir_all(&repo_root).unwrap();
    let reg_unk = make_registry(
        tmp.path(),
        "Ortu",
        &repo_root,
        "dispatch_unknown",
        "goal-unk",
        "run_unk01",
    );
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
                axon_phase_intent: make_phase_intent("u"),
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
                axon_phase_intent: make_phase_intent("r"),
                estimated_tokens: 777
            },
            1001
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

    let tmp_cap = TempDir::new().unwrap();
    let repo_cap = tmp_cap.path().join("repo-ortu");
    fs::create_dir_all(&repo_cap).unwrap();
    let reg_cap = make_registry(
        tmp_cap.path(),
        "Ortu",
        &repo_cap,
        "remediate_diff",
        "goal-cap",
        "run_cap01",
    );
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
        }
    }
    host_cap.shutdown();

    let tmp_ext = TempDir::new().unwrap();
    let reg_ext = make_registry(
        tmp_ext.path(),
        "Ortu",
        &repo_root,
        "remediate_same",
        "goal-ext",
        "run_ext01",
    );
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
                goal_summary: "e".into(),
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
    assert!(
        host_ext
            .run_preaccept_and_remediate("run_ext01", make_preaccept_req(), 1002)
            .unwrap()
            .remediation_order
            .is_some_and(|o| o.waiting_for_external)
    );
    host_ext.shutdown();
}

#[test]
fn validation_strict_json_missing_integrations_and_enra_guard() {
    assert!(parse_strict_json(r#"{"a":1,"a":2}"#).is_err());
    assert!(parse_strict_json(r#"{"x":NaN}"#).is_err());
    assert!(validate_goal_id("a").is_err() && validate_goal_id("goal-ok_1").is_ok());
    assert!(validate_run_id("bad_id").is_err() && validate_run_id("run_ok01").is_ok());
    assert!(validate_sha256_hex("ABCD").is_err() && validate_sha256_hex(CAND_A).is_ok());
    for bad_ref in ["../x", "a/b", "a\\b", "http://x", "a:b", "a b", "a;ls"] {
        assert!(validate_ref_id(bad_ref).is_err());
    }
    assert!(validate_axon_phase_intent(&json!({"mode":"edit","goal":""})).is_err());
    let mut bad_submit = make_submit("preview", "Ortu", "goal-ok", "k1");
    bad_submit["preview_request_sha256"] = json!(PREVIEW_REQ_SHA);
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
    let mut reg = make_registry(tmp2.path(), "Ortu", &repo2, "ok", "goal-enra", "run_enra01");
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
    assert_eq!(parsed["realtime_notifications_supported"], false);
    assert_eq!(parsed["missing_integrations"].as_array().unwrap().len(), 7);
    assert_eq!(
        http_req(
            addr,
            Method::GET,
            "/v1/synoe/master/events?run_id=../../escape&since_seq=0",
            None
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http_req(
            addr,
            Method::POST,
            "/v1/synoe/master/recovery/confirm",
            Some(r#"{"confirmed_by":"a","confirmed_by":"b"}"#)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http_req(
            addr,
            Method::POST,
            "/v1/synoe/master/recovery/confirm",
            Some(r#"{"confirmed_by":"op","extra":1}"#)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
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
    let fp_or_phase = args.get(4).map(String::as_str).unwrap_or("");
    let proj = args.get(5).map(String::as_str).unwrap_or("Ortu");
    let goal = args.get(6).map(String::as_str).unwrap_or("goal-demo-01");
    let run_id = args.get(7).map(String::as_str).unwrap_or("run_demo01");
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let req_sha = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let sub_run = "run_sub01aabbccdd11223344";
    let man_sha = "2222222222222222222222222222222222222222222222222222222222222222";
    let ver_sha = "8888888888888888888888888888888888888888888888888888888888888888";

    if mode == "handoff" {
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 { return; }
        let op = extract_str(&line, "op").unwrap_or_default();
        if tag == "empty_op_err" && op == "synoe_submit" {
            let _ = writeln!(out, "{{\"op\":\"\",\"status\":\"blocked\",\"output\":null,\"errors\":[\"real_backend_error_code\"]}}");
            let _ = out.flush();
            return;
        }
        let resp = match op.as_str() {
            "capabilities" => "{\"op\":\"capabilities\",\"status\":\"ok\",\"output\":{\"inbox_since_schema\":\"synoe.inbox-since/2\",\"legacy_inbox_compat\":false,\"phase_ref_resolution\":\"immutable_handoff_json_under_watch_set_read_only\",\"observe_source_seq_min\":1,\"local_queue_only\":true,\"supported_ops\":[\"capabilities\",\"synoe_submit\",\"claim\",\"observe\",\"inbox_since\"]},\"errors\":[]}".to_string(),
            "inbox_since" => {
                if tag == "inbox_v2_demo" {
                    format!("{{\"op\":\"inbox_since\",\"status\":\"ok\",\"output\":{{\"items\":[{{\"cursor\":1,\"kind\":\"candidate_received\",\"binding\":{{\"project\":\"Demo\",\"goal_id\":\"goal-example\",\"run_id\":\"run_example\",\"attempt_id\":\"att_02\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":\"4444444444444444444444444444444444444444444444444444444444444444\"}},\"event_id\":\"evt_demo_1\",\"manifest_sha256\":\"{man_sha}\",\"review_ref\":\"rev:demo-snap-222222222222:{ver_sha}\",\"state\":\"ready_for_review\",\"notification_category\":\"awaiting_review\",\"evidence_gaps\":[\"independent_review_missing\"]}},{{\"cursor\":1,\"kind\":\"candidate_received\",\"binding\":{{\"project\":\"Demo\",\"goal_id\":\"goal-example\",\"run_id\":\"run_bad01\",\"attempt_id\":\"att_02\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":null}},\"event_id\":\"evt_bad_1\",\"manifest_sha256\":null,\"review_ref\":null,\"state\":\"checked\"}}],\"isolated_items\":[{{\"project\":\"Demo\",\"event_id\":\"evt_up_iso\",\"reason\":\"bad_manifest\"}}],\"next_cursor\":1,\"has_more\":false}},\"errors\":[]}}")
                } else if tag == "inbox_v2_example" {
                    format!("{{\"op\":\"inbox_since\",\"status\":\"ok\",\"output\":{{\"items\":[{{\"cursor\":1,\"kind\":\"candidate_received\",\"binding\":{{\"project\":\"Example\",\"goal_id\":\"goal-example\",\"run_id\":\"run_example\",\"attempt_id\":\"att_02\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":\"5555555555555555555555555555555555555555555555555555555555555555\"}},\"event_id\":\"evt_ex_1\",\"manifest_sha256\":\"{man_sha}\",\"review_ref\":\"rev:example-snap-222222222222:{ver_sha}\",\"state\":\"needs_evidence\",\"notification_category\":\"needs_evidence\",\"evidence_gaps\":[\"tests_missing_pass\"]}}],\"isolated_items\":[],\"next_cursor\":1,\"has_more\":false}},\"errors\":[]}}")
                } else {
                    let kind_lower = kind.to_ascii_lowercase();
                    format!("{{\"op\":\"inbox_since\",\"status\":\"ok\",\"output\":{{\"items\":[{{\"cursor\":1,\"kind\":\"candidate_received\",\"binding\":{{\"project\":\"{kind}\",\"goal_id\":\"goal-ext-1\",\"run_id\":\"run_ext1\",\"attempt_id\":\"att_01\",\"epoch\":1,\"baseline_commit\":\"1111111111111111111111111111111111111111\",\"candidate_sha256\":\"4444444444444444444444444444444444444444444444444444444444444444\"}},\"event_id\":\"inb_{kind}_1\",\"manifest_sha256\":\"{man_sha}\",\"review_ref\":\"rev:{kind_lower}-snap-222222222222:{ver_sha}\",\"state\":\"ready_for_review\",\"notification_category\":\"awaiting_review\",\"evidence_gaps\":[\"independent_review_missing\"]}}],\"isolated_items\":[],\"next_cursor\":1,\"has_more\":false}},\"errors\":[]}}")
                }
            }
            "synoe_submit" => {
                if line.contains("\"mode\":\"preview\"") {
                    format!("{{\"op\":\"synoe_submit\",\"status\":\"ok\",\"output\":{{\"schema\":\"synoe.submit/1\",\"mode\":\"preview\",\"request_sha256\":\"{req_sha}\",\"state\":\"preview\",\"local_queue_only\":true}},\"errors\":[]}}")
                } else if line.contains(req_sha) {
                    format!("{{\"op\":\"synoe_submit\",\"status\":\"ok\",\"output\":{{\"schema\":\"synoe.submit/1\",\"mode\":\"commit\",\"request_sha256\":\"{req_sha}\",\"submit_run_id\":\"{sub_run}\",\"run_id\":\"{sub_run}\",\"state\":\"queued_local\"}},\"errors\":[]}}")
                } else {
                    "{\"op\":\"synoe_submit\",\"status\":\"blocked\",\"output\":null,\"errors\":[\"missing_preview_request_sha256\"]}".to_string()
                }
            }
            "claim" => format!("{{\"op\":\"claim\",\"status\":\"ok\",\"output\":{{\"claim_ref\":\"claim_01\",\"phase_ref\":\"{fp_or_phase}\",\"state\":\"claimed\"}},\"errors\":[]}}"),
            "observe" => {
                let _ = fs::write(env::current_dir().unwrap().join("observe_log.txt"), &line);
                "{\"op\":\"observe\",\"status\":\"ok\",\"output\":{\"stored\":true,\"deduplicated\":false,\"seq\":2,\"source_seq\":1,\"next_expected_source_seq\":2},\"errors\":[]}".to_string()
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
                "{\"tools\":[{\"name\":\"axon_phase\",\"inputSchema\":{\"type\":\"object\",\"oneOf\":[{\"type\":\"object\",\"required\":[\"tasks\"],\"properties\":{\"tasks\":{\"type\":\"array\"}}},{\"type\":\"object\",\"additionalProperties\":false,\"required\":[\"goal\",\"acceptanceCriteria\"],\"properties\":{\"mode\":{\"type\":\"string\",\"enum\":[\"plan\"]},\"goal\":{\"type\":\"string\"},\"acceptanceCriteria\":{\"type\":\"array\"},\"contextFiles\":{\"type\":\"array\"},\"writableFiles\":{\"type\":\"array\"},\"stopConditions\":{\"type\":\"array\"},\"maxTotalTokens\":{\"type\":\"integer\"},\"requireHardTokenCap\":{\"type\":\"boolean\"},\"phaseId\":{\"type\":\"string\"}}}]}},{\"name\":\"axon_job_status\"},{\"name\":\"axon_status\"}]}".to_string()
            }
        } else if method == "tools/call" {
            let tool = extract_str(trimmed, "name").unwrap_or_default();
            let text = handle_tool(kind, &tool, tag, fp_or_phase, proj, goal, run_id, trimmed);
            if text == "__EXIT__" { return; }
            let escaped = escape_json(&text);
            format!("{{\"content\":[{{\"type\":\"text\",\"text\":\"{escaped}\"}}]}}")
        } else {
            "{}".to_string()
        };
        let _ = writeln!(out, "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}");
        let _ = out.flush();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_tool(kind: &str, tool: &str, tag: &str, fp: &str, proj: &str, goal: &str, run_id: &str, raw: &str) -> String {
    match (kind, tool) {
        ("gov", "synoe_watch") => "{\"events\":[]}".to_string(),
        ("gov", "synoe_review") => "{\"recommendation\":\"ready_for_independent_review\",\"independent_verdict_issued\":false}".to_string(),
        ("axon", "axon_status") => format!("{{\"sessionBinding\":{{\"project\":\"{proj}\",\"rootFingerprint\":\"{fp}\",\"currentHead\":\"1111111111111111111111111111111111111111\",\"headDrifted\":false,\"authExpired\":false,\"writerEnabled\":true,\"worktreeOnly\":true,\"allowRecursion\":false,\"maxCostTier\":\"free_pool\",\"canonicalRootVerified\":true,\"gitRootVerified\":true,\"isUmbrellaRoot\":false}},\"capabilities\":{{\"contractVersion\":\"axon.checked.phase/1\",\"limits\":{{\"hardTokenCapGuaranteed\":true}},\"phaseFieldMap\":{{\"goalId\":\"phaseId\"}},\"unsupportedFields\":[\"repoRoot\"]}}}}"),
        ("axon", "axon_phase") => {
            if tag == "dispatch_unknown" { "__EXIT__".to_string() }
            else { format!("{{\"status\":\"accepted\",\"jobId\":\"axon_job_secret_99\",\"executionPath\":\"async\",\"reconciliation\":{{\"executionPath\":\"async\",\"jobId\":\"axon_job_secret_99\",\"acceptanceState\":\"accepted\",\"observationDegraded\":false}},\"synoeProjection\":{{\"schemaVersion\":\"axon.handoff/1\",\"binding\":{{\"project\":\"{proj}\",\"goalId\":\"{goal}\",\"runId\":\"{run_id}\",\"attemptId\":\"att_01\",\"epoch\":1,\"baselineCommit\":\"1111111111111111111111111111111111111111\",\"rootFingerprint\":\"{fp}\"}},\"state\":\"accepted\",\"reconciliation\":{{\"executionPath\":\"async\",\"jobId\":\"axon_job_secret_99\",\"acceptanceState\":\"accepted\",\"observationDegraded\":false}},\"executor\":{{\"workerModels\":[\"fixture\"]}},\"usage\":{{\"knownSpentFloor\":0,\"reservedTokens\":1200,\"usageComplete\":true,\"unknownReason\":null,\"costKnown\":true}},\"autoMerged\":false,\"independentReviewIssued\":false}}}}") }
        }
        ("axon", "axon_job_status") => {
            if !raw.contains("\"jobId\"") { return "{\"job\":{\"status\":\"failed\"}}".to_string(); }
            "{\"job\":{\"status\":\"completed\",\"usage\":{\"totalTokens\":800,\"usageKnown\":true}}}".to_string()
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
    let mut out = String::new();
    let mut chars = rest[1..].chars();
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
    let (mut depth, mut in_str, mut esc) = (0i32, false, false);
    for (i, c) in rest.char_indices() {
        if in_str {
            if esc { esc = false; } else if c == '\\' { esc = true; } else if c == '"' { in_str = false; }
            continue;
        }
        match c { '"' => in_str = true, '{' => depth += 1, '}' => { depth -= 1; if depth == 0 { return rest[..=i].to_string(); } }, _ => {} }
    }
    "null".to_string()
}
"#;
