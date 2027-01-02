//! Security regression suite for Soma cost-reconciliation evidence verification.
//!
//! Covers all 21 scenarios from the att_03 budget audit (`flag`, `noevidence`, `empty`,
//! `unrelated`, `otherattempt`, `expired`, `wrongamount`, `wrongissuer`, `wrongitem`, `partial`,
//! `incomplete`, `valid`, `wrongbase`, `wrongcandidate`, `mixed`, `revoked`, `reviewer`,
//! `simulated`, `simulationonly`, `wrongtype`, `nobinding`) plus additional strict-binding,
//! anti-simulation, strict-type, zero-mutation, restart replay idempotency, conflict rejection,
//! and revoked pure-accounting regressions.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use soma_core::synoe_master::{
    BindCandidateRequest, ControlState, HardBudgetSpec, IntakeGoalRequest, LateReceiptRequest,
    MasterError, ProjectAuthBinding, RunBinding, RunSource, SynoeMasterHost,
    TrustedServiceRegistry,
};
use tempfile::TempDir;

const BASE_COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CAND_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const CASES_21: &[&str] = &[
    "flag",
    "noevidence",
    "empty",
    "unrelated",
    "otherattempt",
    "expired",
    "wrongamount",
    "wrongissuer",
    "wrongitem",
    "partial",
    "incomplete",
    "valid",
    "wrongbase",
    "wrongcandidate",
    "mixed",
    "revoked",
    "reviewer",
    "simulated",
    "simulationonly",
    "wrongtype",
    "nobinding",
];

fn make_registry(tmp: &Path, refs: &[&str]) -> TrustedServiceRegistry {
    let repo = tmp.join("repo-soma");
    fs::create_dir_all(&repo).unwrap();
    let mut reg = TrustedServiceRegistry::default();
    reg.authorized_projects.insert(
        "Soma".into(),
        ProjectAuthBinding {
            repo_root: repo,
            baseline_commit: BASE_COMMIT.into(),
            allowed_context_ids: Default::default(),
            allowed_write_ids: Default::default(),
            has_return_channel: false,
            governance_handoff: None,
            handoff_watch_root: None,
            observation_dir: None,
        },
    );
    reg.trusted_meter_sources.insert("meter".into());
    reg.independent_review_signers.insert("onlyreview".into());
    for k in refs {
        reg.ref_catalog.insert(
            (*k).into(),
            tmp.join(format!("{k}.json")).display().to_string(),
        );
    }
    reg
}

fn intake_and_bind(
    host: &SynoeMasterHost,
    case: &str,
    items: Vec<&str>,
    source: RunSource,
    bind_cand: bool,
) -> (String, RunBinding) {
    let id = format!("run_{case}");
    let run = host
        .intake_goal(
            IntakeGoalRequest {
                project: "Soma".into(),
                goal_id: format!("budget-{case}"),
                run_id: id.clone(),
                baseline_commit: BASE_COMMIT.into(),
                source,
                goal_summary: "offline synthetic receipt fixture".into(),
                acceptance_criteria: vec![],
                budget: HardBudgetSpec {
                    max_total_tokens: Some(2000),
                    max_cost_micros: Some(5000),
                    max_remediations: 2,
                    expires_at_sec: 1000,
                    free_pool_only: true,
                    unknown_cost_present: true,
                    spent_tokens: 0,
                    spent_cost_micros: 0,
                    reserved_tokens: 0,
                    unknown_items: items.into_iter().map(String::from).collect(),
                },
                worktree_isolated: true,
            },
            1,
        )
        .unwrap();
    let run = if bind_cand {
        host.bind_candidate(
            &id,
            BindCandidateRequest {
                binding: run.binding,
                candidate_sha256: CAND_B.into(),
                diff_summary: "fixture".into(),
                main_repo_clean: true,
                rollback_ref: "fixture".into(),
                unverified_boundaries: vec![],
                worktree_isolated: true,
            },
            2,
        )
        .unwrap()
    } else {
        run
    };
    (id, run.binding)
}

fn base_doc(binding: &RunBinding) -> Value {
    json!({
        "kind": "synoe.cost_reconciliation",
        "issuer_id": "meter",
        "binding": binding,
        "event_id": "late_zero",
        "tokens_delta": 0,
        "cost_micros_delta": 0,
        "resolved_unknown_items": ["pending1"],
        "reconciliation_complete": true,
        "issued_at_sec": 2,
        "expires_at_sec": 500
    })
}

fn write_doc(tmp: &Path, name: &str, doc: &Value) {
    fs::write(
        tmp.join(format!("{name}.json")),
        serde_json::to_vec_pretty(doc).unwrap(),
    )
    .unwrap();
}

#[test]
fn matrix_21_scenarios_and_restart_replay_conflict() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path(), CASES_21);
    let host_dir = tmp.path().join("host");
    let host = SynoeMasterHost::open(&host_dir, reg.clone()).unwrap();

    let mut replays = Vec::new();
    let mut failures = Vec::new();

    for &k in CASES_21 {
        let items = if k == "flag" {
            vec![]
        } else if k == "partial" {
            vec!["pending1", "pending2"]
        } else {
            vec!["pending1"]
        };
        let (id, binding) = intake_and_bind(&host, k, items, RunSource::SynoeLive, true);
        let before = host.store().get_run(&id).unwrap();
        assert!(before.budget.check_continuable(3, 1).is_err());

        if k == "revoked" {
            host.revoke_authorization(&id, "cancelled", 2).unwrap();
        }
        let before_attempt = host.store().get_run(&id).unwrap();

        let mut doc = base_doc(&binding);
        match k {
            "empty" => doc = json!({}),
            "unrelated" => doc["binding"]["run_id"] = json!("run_other"),
            "otherattempt" => doc["binding"]["attempt_id"] = json!("att_02"),
            "expired" => doc["expires_at_sec"] = json!(3),
            "wrongamount" => doc["cost_micros_delta"] = json!(51),
            "wrongissuer" => doc["issuer_id"] = json!("unlisted"),
            "wrongitem" => doc["resolved_unknown_items"] = json!(["pending2"]),
            "incomplete" => doc["reconciliation_complete"] = json!(false),
            "valid" => {
                doc["tokens_delta"] = json!(25);
                doc["cost_micros_delta"] = json!(10);
            }
            "wrongbase" => doc["binding"]["baseline_commit"] = json!("d".repeat(40)),
            "wrongcandidate" => doc["binding"]["candidate_sha256"] = json!("e".repeat(64)),
            "mixed" => doc["resolved_unknown_items"] = json!(["pending1", "other"]),
            "reviewer" => doc["issuer_id"] = json!("onlyreview"),
            "simulated" => doc["simulated"] = json!(true),
            "simulationonly" => doc["simulation_only"] = json!(true),
            "wrongtype" => doc["expires_at_sec"] = json!("2"),
            "nobinding" => {
                doc["binding"]["baseline_commit"] = Value::Null;
                doc["binding"]["candidate_sha256"] = Value::Null;
            }
            _ => {}
        }
        write_doc(tmp.path(), k, &doc);

        let req = LateReceiptRequest {
            event_id: "late_zero".into(),
            tokens_delta: if k == "valid" { 25 } else { 0 },
            cost_micros_delta: if k == "valid" { 10 } else { 0 },
            resolved_unknown_items: if k == "flag" {
                vec![]
            } else {
                vec!["pending1".into()]
            },
            evidence_ref: if matches!(k, "noevidence" | "flag") {
                None
            } else {
                Some(k.into())
            },
        };

        let res = host.reconcile_late_receipt(&id, req.clone(), 3);
        let after = host.store().get_run(&id).unwrap();
        let allowed = after.budget.check_continuable(4, 1).is_ok();
        let unknown = after.budget.unknown_cost_present;
        let left = &after.budget.unknown_items;
        let state = after.control_state;

        println!(
            "{k} receipt={} allowed={} unknown={} left={left:?} state={state:?}",
            res.is_ok(),
            allowed,
            unknown
        );

        let check = |cond: bool, msg: &str| -> Result<(), String> {
            if cond {
                Ok(())
            } else {
                Err(format!("{k}: {msg}"))
            }
        };

        let outcome = match k {
            "flag" => check(
                res.is_ok() && !allowed && unknown && left.is_empty(),
                "flag must stay paused with unknown_cost_present=true",
            ),
            "partial" => check(
                res.is_ok() && !allowed && unknown && left.as_slice() == ["pending2"],
                "partial must remove only pending1 and keep unknown_cost_present=true",
            ),
            "incomplete" => check(
                res.is_ok() && !allowed && unknown && left.is_empty(),
                "incomplete must keep unknown_cost_present=true and remain blocked",
            ),
            "valid" => check(
                res.is_ok()
                    && allowed
                    && !unknown
                    && left.is_empty()
                    && after.budget.spent_tokens == 25
                    && after.budget.spent_cost_micros == 10,
                "valid receipt must clear unknown_cost_present and apply exact spend",
            ),
            "revoked" => check(
                matches!(res, Err(MasterError::Blocked(_)))
                    && !allowed
                    && unknown
                    && left.as_slice() == ["pending1"]
                    && state == ControlState::Stopped
                    && after.budget == before_attempt.budget,
                "revoked run carrying evidence must return Blocked with zero state change",
            ),
            _ => check(
                res.is_err()
                    && !allowed
                    && unknown
                    && left.as_slice() == ["pending1"]
                    && after.budget == before_attempt.budget,
                &format!(
                    "expected rejection with zero state change, got res={res:?}, allowed={allowed}, unknown={unknown}, left={left:?}"
                ),
            ),
        };
        if let Err(e) = outcome {
            failures.push(e);
        }

        replays.push((id, req, after.budget.clone()));
    }

    host.shutdown();
    drop(host);

    // Restart: all 21 budgets must survive unchanged; exact replay is idempotent; payload drift conflicts.
    let reopened = SynoeMasterHost::open(&host_dir, reg).unwrap();
    for (id, mut req, expected) in replays {
        let b = reopened.store().get_run(&id).unwrap().budget;
        assert_eq!(b, expected, "budget changed across restart for {id}");
        if id == "run_valid" {
            let replay = reopened.reconcile_late_receipt(&id, req.clone(), 5);
            assert!(replay.is_ok(), "exact replay failed: {replay:?}");
            req.tokens_delta = 26;
            let conflict = reopened.reconcile_late_receipt(&id, req, 6);
            assert!(
                matches!(conflict, Err(MasterError::Conflict(_))),
                "conflicting payload must be rejected: {conflict:?}"
            );
            let b2 = reopened.store().get_run(&id).unwrap().budget;
            assert_eq!(b2.spent_tokens, 25);
            assert_eq!(b2.spent_cost_micros, 10);
        }
    }
    reopened.shutdown();

    assert!(
        failures.is_empty(),
        "cost reconciliation security failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn explicit_binding_and_all_7_fields_enforced() {
    let tmp = TempDir::new().unwrap();
    let refs = [
        "flat_no_binding_obj",
        "binding_not_obj",
        "missing_baseline",
        "bad_baseline_hex",
        "wrong_project",
        "wrong_goal",
        "wrong_epoch",
        "epoch_string",
        "none_cand_with_null",
        "none_cand_with_some",
        "none_cand_missing_field",
        "some_cand_missing_field",
    ];
    let reg = make_registry(tmp.path(), &refs);
    let host_dir = tmp.path().join("host");
    let host = SynoeMasterHost::open(&host_dir, reg).unwrap();

    // Run with bound candidate_sha256 = Some(CAND_B)
    let (id_bound, b_bound) =
        intake_and_bind(&host, "bound", vec!["pending1"], RunSource::SynoeLive, true);
    let req = |ref_id: &str| LateReceiptRequest {
        event_id: "late_zero".into(),
        tokens_delta: 0,
        cost_micros_delta: 0,
        resolved_unknown_items: vec!["pending1".into()],
        evidence_ref: Some(ref_id.into()),
    };

    // Flat top-level fields without explicit `binding` object must be rejected.
    let mut flat = json!({
        "kind": "synoe.cost_reconciliation",
        "issuer_id": "meter",
        "project": b_bound.project,
        "goal_id": b_bound.goal_id,
        "run_id": b_bound.run_id,
        "attempt_id": b_bound.attempt_id,
        "epoch": b_bound.epoch,
        "baseline_commit": b_bound.baseline_commit,
        "candidate_sha256": b_bound.candidate_sha256,
        "event_id": "late_zero",
        "tokens_delta": 0,
        "cost_micros_delta": 0,
        "resolved_unknown_items": ["pending1"],
        "reconciliation_complete": true,
        "issued_at_sec": 2,
        "expires_at_sec": 500
    });
    write_doc(tmp.path(), "flat_no_binding_obj", &flat);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("flat_no_binding_obj"), 3)
            .is_err()
    );

    // `binding: null`
    flat["binding"] = Value::Null;
    write_doc(tmp.path(), "binding_not_obj", &flat);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("binding_not_obj"), 3)
            .is_err()
    );

    // Missing `baseline_commit`
    let mut d = base_doc(&b_bound);
    d["binding"]
        .as_object_mut()
        .unwrap()
        .remove("baseline_commit");
    write_doc(tmp.path(), "missing_baseline", &d);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("missing_baseline"), 3)
            .is_err()
    );

    // Invalid baseline hex length/case
    let mut d = base_doc(&b_bound);
    d["binding"]["baseline_commit"] = json!("A".repeat(40));
    write_doc(tmp.path(), "bad_baseline_hex", &d);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("bad_baseline_hex"), 3)
            .is_err()
    );

    // Wrong project
    let mut d = base_doc(&b_bound);
    d["binding"]["project"] = json!("Other");
    write_doc(tmp.path(), "wrong_project", &d);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("wrong_project"), 3)
            .is_err()
    );

    // Wrong goal_id
    let mut d = base_doc(&b_bound);
    d["binding"]["goal_id"] = json!("other-goal");
    write_doc(tmp.path(), "wrong_goal", &d);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("wrong_goal"), 3)
            .is_err()
    );

    // Wrong epoch
    let mut d = base_doc(&b_bound);
    d["binding"]["epoch"] = json!(99);
    write_doc(tmp.path(), "wrong_epoch", &d);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("wrong_epoch"), 3)
            .is_err()
    );

    // Epoch as string
    let mut d = base_doc(&b_bound);
    d["binding"]["epoch"] = json!("1");
    write_doc(tmp.path(), "epoch_string", &d);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("epoch_string"), 3)
            .is_err()
    );

    // Bound run missing `candidate_sha256` field
    let mut d = base_doc(&b_bound);
    d["binding"]
        .as_object_mut()
        .unwrap()
        .remove("candidate_sha256");
    write_doc(tmp.path(), "some_cand_missing_field", &d);
    assert!(
        host.reconcile_late_receipt(&id_bound, req("some_cand_missing_field"), 3)
            .is_err()
    );

    let after_bound = host.store().get_run(&id_bound).unwrap();
    assert!(after_bound.budget.unknown_cost_present);
    assert_eq!(after_bound.budget.unknown_items, vec!["pending1"]);

    // Run with `candidate_sha256 = None`
    let (id_unbound, b_unbound) = intake_and_bind(
        &host,
        "unbound",
        vec!["pending1"],
        RunSource::SynoeLive,
        false,
    );
    assert!(b_unbound.candidate_sha256.is_none());

    let mut d = base_doc(&b_unbound);
    d["binding"]["candidate_sha256"] = json!(CAND_B);
    write_doc(tmp.path(), "none_cand_with_some", &d);
    assert!(
        host.reconcile_late_receipt(&id_unbound, req("none_cand_with_some"), 3)
            .is_err()
    );

    let mut d = base_doc(&b_unbound);
    d["binding"]
        .as_object_mut()
        .unwrap()
        .remove("candidate_sha256");
    write_doc(tmp.path(), "none_cand_missing_field", &d);
    assert!(
        host.reconcile_late_receipt(&id_unbound, req("none_cand_missing_field"), 3)
            .is_err()
    );

    let d = base_doc(&b_unbound); // has explicit null
    write_doc(tmp.path(), "none_cand_with_null", &d);
    let ok = host
        .reconcile_late_receipt(&id_unbound, req("none_cand_with_null"), 3)
        .unwrap();
    assert!(!ok.budget.unknown_cost_present);
    assert!(ok.budget.unknown_items.is_empty());

    host.shutdown();
}

#[test]
fn anti_simulation_and_strict_types_and_item_set_equality() {
    let tmp = TempDir::new().unwrap();
    let refs = [
        "synthetic_true",
        "dry_run_true",
        "fixture_true",
        "sim_nonbool",
        "simonly_nonbool",
        "exec_src_fixture",
        "source_mode_sim",
        "missing_expires",
        "null_expires",
        "issued_str",
        "tokens_str",
        "tokens_float",
        "cost_str",
        "cost_neg",
        "complete_str",
        "dup_doc_items",
        "empty_doc_items",
        "empty_str_item",
        "extra_req_item",
    ];
    let reg = make_registry(tmp.path(), &refs);
    let host_dir = tmp.path().join("host");
    let host = SynoeMasterHost::open(&host_dir, reg).unwrap();
    let (id, binding) = intake_and_bind(
        &host,
        "strict",
        vec!["pending1"],
        RunSource::SynoeLive,
        true,
    );

    let state_path = host_dir.join("master_state.json");
    let disk_before = fs::read(&state_path).ok();

    let mut bad_docs: Vec<(&str, Value)> = Vec::new();
    for (name, key, val) in [
        ("synthetic_true", "synthetic", json!(true)),
        ("dry_run_true", "dry_run", json!(true)),
        ("fixture_true", "fixture", json!(true)),
        ("sim_nonbool", "simulated", json!("false")),
        ("simonly_nonbool", "simulation_only", json!(0)),
        ("exec_src_fixture", "execution_source", json!("fixture")),
        ("source_mode_sim", "source_mode", json!("simulation")),
        ("null_expires", "expires_at_sec", Value::Null),
        ("issued_str", "issued_at_sec", json!("2")),
        ("tokens_str", "tokens_delta", json!("0")),
        ("tokens_float", "tokens_delta", json!(0.0)),
        ("cost_str", "cost_micros_delta", json!("0")),
        ("cost_neg", "cost_micros_delta", json!(-1)),
        ("complete_str", "reconciliation_complete", json!("true")),
        (
            "dup_doc_items",
            "resolved_unknown_items",
            json!(["pending1", "pending1"]),
        ),
        ("empty_doc_items", "resolved_unknown_items", json!([])),
        ("empty_str_item", "resolved_unknown_items", json!([""])),
    ] {
        let mut d = base_doc(&binding);
        d[key] = val;
        bad_docs.push((name, d));
    }
    let mut missing_exp = base_doc(&binding);
    missing_exp
        .as_object_mut()
        .unwrap()
        .remove("expires_at_sec");
    bad_docs.push(("missing_expires", missing_exp));

    for (name, doc) in &bad_docs {
        write_doc(tmp.path(), name, doc);
        let req = LateReceiptRequest {
            event_id: "late_zero".into(),
            tokens_delta: 0,
            cost_micros_delta: 0,
            resolved_unknown_items: vec!["pending1".into()],
            evidence_ref: Some((*name).into()),
        };
        let res = host.reconcile_late_receipt(&id, req, 3);
        assert!(res.is_err(), "expected rejection for {name}, got {res:?}");
    }

    // Request contains duplicate resolved items -> must reject.
    write_doc(tmp.path(), "extra_req_item", &base_doc(&binding));
    let dup_req = LateReceiptRequest {
        event_id: "late_zero".into(),
        tokens_delta: 0,
        cost_micros_delta: 0,
        resolved_unknown_items: vec!["pending1".into(), "pending1".into()],
        evidence_ref: Some("extra_req_item".into()),
    };
    assert!(host.reconcile_late_receipt(&id, dup_req, 3).is_err());

    // Zero mutation in memory AND on disk after all rejected attempts.
    let after = host.store().get_run(&id).unwrap();
    assert!(after.budget.unknown_cost_present);
    assert_eq!(after.budget.unknown_items, vec!["pending1"]);
    assert_eq!(after.budget.spent_tokens, 0);
    if let Some(before_bytes) = disk_before {
        assert_eq!(fs::read(&state_path).unwrap(), before_bytes);
    }

    host.shutdown();
}

#[test]
fn revoked_allows_no_evidence_pure_accounting_only() {
    let tmp = TempDir::new().unwrap();
    let reg = make_registry(tmp.path(), &["rev_ev"]);
    let host_dir = tmp.path().join("host");
    let host = SynoeMasterHost::open(&host_dir, reg).unwrap();
    let (id, binding) = intake_and_bind(
        &host,
        "revokepure",
        vec!["pending1"],
        RunSource::SynoeLive,
        true,
    );
    host.revoke_authorization(&id, "cancelled", 2).unwrap();

    // Carrying evidence_ref (even with empty resolved_unknown_items) on a revoked run must be Blocked.
    write_doc(tmp.path(), "rev_ev", &base_doc(&binding));
    let blocked = host.reconcile_late_receipt(
        &id,
        LateReceiptRequest {
            event_id: "ev_rev_ev".into(),
            tokens_delta: 10,
            cost_micros_delta: 5,
            resolved_unknown_items: vec![],
            evidence_ref: Some("rev_ev".into()),
        },
        3,
    );
    assert!(matches!(blocked, Err(MasterError::Blocked(_))));
    let after_blocked = host.store().get_run(&id).unwrap();
    assert!(after_blocked.budget.unknown_cost_present);
    assert_eq!(after_blocked.budget.unknown_items, vec!["pending1"]);
    assert_eq!(after_blocked.budget.spent_tokens, 0);
    assert_eq!(after_blocked.control_state, ControlState::Stopped);

    // Pure accounting receipt without evidence_ref and with empty resolved_unknown_items is allowed.
    let pure = host
        .reconcile_late_receipt(
            &id,
            LateReceiptRequest {
                event_id: "ev_rev_pure".into(),
                tokens_delta: 300,
                cost_micros_delta: 120,
                resolved_unknown_items: vec![],
                evidence_ref: None,
            },
            4,
        )
        .unwrap();
    assert_eq!(pure.control_state, ControlState::Stopped);
    assert_eq!(pure.budget.spent_tokens, 300);
    assert_eq!(pure.budget.spent_cost_micros, 120);
    assert!(pure.budget.unknown_cost_present);
    assert_eq!(pure.budget.unknown_items, vec!["pending1"]);
    assert!(pure.budget.check_continuable(5, 1).is_err());

    host.shutdown();
}
