#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use soma_core::synoe_due_intent::{
    DueCrashPoint, DueEntryKind, DueIntentStatus, DueIntentStore, EnqueueDueIntentRequest,
};
use soma_core::synoe_policy::{
    AuthDimensions, ContextFragmentLabel, DataSensitivity, IndependentPublicTemplate,
    PolicyCostTier, PolicyDecision, PolicyDenyReason, PolicyError, PolicyEvaluator, PolicyRequest,
};
use soma_core::{TaskKind, TaskStore};
use tempfile::TempDir;

fn set_of(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn base_dims(project: &str) -> AuthDimensions {
    AuthDimensions {
        project_id: project.to_string(),
        workspace_paths: vec!["src".to_string(), "tests".to_string()],
        allowed_destinations: set_of(&["local", "free-pool.example"]),
        allowed_tools: set_of(&["read_file", "edit_file", "run_tests"]),
        write_permitted: true,
        max_cost_tier: PolicyCostTier::FreePool,
        policy_version: 1,
    }
}

fn base_req(task_id: &str, project: &str) -> PolicyRequest {
    PolicyRequest {
        task_id: task_id.to_string(),
        project_id: project.to_string(),
        workspace_path: "src/lib.rs".to_string(),
        destination_domain: "free-pool.example".to_string(),
        tool_name: "read_file".to_string(),
        tool_version: "v1".to_string(),
        purpose: "code_review".to_string(),
        requires_write: false,
        cost_tier: PolicyCostTier::FreePool,
        policy_version: 1,
        context_fragments: Vec::new(),
        is_external_send: true,
    }
}

#[test]
fn policy_enforces_all_dimensions_and_reuses_cached_grants() {
    let mut ev = PolicyEvaluator::new(1).unwrap();
    ev.install_grant("g_root", "t1", base_dims("proj-a"), Some(10_000))
        .unwrap();

    // First matching evaluation caches grant without prompting.
    let first = ev.evaluate(&base_req("t1", "proj-a"), 1_000);
    assert!(matches!(
        first,
        PolicyDecision::Allow {
            reused_from_cache: false,
            prompt_required: false,
            ..
        }
    ));
    assert_eq!(ev.prompts_issued(), 0);

    // Identical subsequent evaluation hits cache with zero extra prompts.
    let second = ev.evaluate(&base_req("t1", "proj-a"), 1_100);
    assert!(matches!(
        second,
        PolicyDecision::Allow {
            reused_from_cache: true,
            prompt_required: false,
            ..
        }
    ));
    assert_eq!(ev.prompts_issued(), 0);

    // Cross-project denied.
    assert!(matches!(
        ev.evaluate(&base_req("t1", "proj-b"), 1_200),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::CrossProjectAccess { .. }
        }
    ));

    // Path traversal and out-of-scope path denied.
    let mut trav = base_req("t1", "proj-a");
    trav.workspace_path = "src/../secrets/id_rsa".to_string();
    assert!(matches!(
        ev.evaluate(&trav, 1_200),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::WorkspacePathOutOfScope { .. }
        }
    ));
    let mut sibling_prefix = base_req("t1", "proj-a");
    sibling_prefix.workspace_path = "src2/lib.rs".to_string();
    assert!(matches!(
        ev.evaluate(&sibling_prefix, 1_200),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::WorkspacePathOutOfScope { .. }
        }
    ));

    // Disallowed destination, tool, cost tier, expiry, policy_version denied.
    let mut bad_dest = base_req("t1", "proj-a");
    bad_dest.destination_domain = "paid.example".to_string();
    assert!(matches!(
        ev.evaluate(&bad_dest, 1_200),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::DestinationNotAllowed { .. }
        }
    ));

    let mut bad_tool = base_req("t1", "proj-a");
    bad_tool.tool_name = "rm_rf".to_string();
    assert!(matches!(
        ev.evaluate(&bad_tool, 1_200),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::ToolNotAllowed { .. }
        }
    ));

    let mut bad_cost = base_req("t1", "proj-a");
    bad_cost.cost_tier = PolicyCostTier::PaidTier;
    assert!(matches!(
        ev.evaluate(&bad_cost, 1_200),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::CostTierExceeded { .. }
        }
    ));

    assert!(matches!(
        ev.evaluate(&base_req("t1", "proj-a"), 10_001),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::GrantExpired { .. }
        }
    ));

    let mut bad_ver = base_req("t1", "proj-a");
    bad_ver.policy_version = 2;
    assert!(matches!(
        ev.evaluate(&bad_ver, 1_200),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::PolicyVersionMismatch {
                expected: 1,
                got: 2
            }
        }
    ));

    // Unknown task needs approval and increments prompt count.
    assert!(matches!(
        ev.evaluate(&base_req("t_unknown", "proj-a"), 1_200),
        PolicyDecision::NeedsApproval { .. }
    ));
    assert_eq!(ev.prompts_issued(), 1);
}

#[test]
fn policy_enforces_monotonic_child_scope_narrowing() {
    let mut ev = PolicyEvaluator::new(1).unwrap();
    let mut parent = base_dims("proj-a");
    parent.write_permitted = false;
    ev.install_grant("g_parent", "parent", parent.clone(), Some(5_000))
        .unwrap();

    // Narrowed child grant succeeds.
    let child_dims = AuthDimensions {
        project_id: "proj-a".to_string(),
        workspace_paths: vec!["src/ui".to_string()],
        allowed_destinations: set_of(&["local"]),
        allowed_tools: set_of(&["read_file"]),
        write_permitted: false,
        max_cost_tier: PolicyCostTier::LocalOnly,
        policy_version: 1,
    };
    ev.derive_child_grant(
        "g_parent",
        "g_child_ok",
        "child_ok",
        child_dims,
        Some(4_000),
    )
    .unwrap();

    // Widening write permission rejected.
    let mut widen_write = parent.clone();
    widen_write.write_permitted = true;
    assert!(matches!(
        ev.derive_child_grant("g_parent", "g_bad_w", "c1", widen_write, Some(4_000)),
        Err(PolicyError::ScopeWideningDenied { dimension, .. }) if dimension == "write_permitted"
    ));

    // Widening cost tier rejected.
    let mut widen_cost = parent.clone();
    widen_cost.max_cost_tier = PolicyCostTier::PaidTier;
    assert!(matches!(
        ev.derive_child_grant("g_parent", "g_bad_c", "c2", widen_cost, Some(4_000)),
        Err(PolicyError::ScopeWideningDenied { dimension, .. }) if dimension == "max_cost_tier"
    ));

    // Widening tools rejected.
    let mut widen_tool = parent.clone();
    widen_tool.allowed_tools.insert("shell_exec".to_string());
    assert!(matches!(
        ev.derive_child_grant("g_parent", "g_bad_t", "c3", widen_tool, Some(4_000)),
        Err(PolicyError::ScopeWideningDenied { dimension, .. }) if dimension == "allowed_tools"
    ));

    // Widening destination rejected.
    let mut widen_dest = parent.clone();
    widen_dest
        .allowed_destinations
        .insert("evil-external.example".to_string());
    assert!(matches!(
        ev.derive_child_grant("g_parent", "g_bad_d", "c4", widen_dest, Some(4_000)),
        Err(PolicyError::ScopeWideningDenied { dimension, .. }) if dimension == "allowed_destinations"
    ));

    // Widening workspace path rejected.
    let mut widen_path = parent.clone();
    widen_path.workspace_paths = vec!["crates".to_string()];
    assert!(matches!(
        ev.derive_child_grant("g_parent", "g_bad_p", "c5", widen_path, Some(4_000)),
        Err(PolicyError::ScopeWideningDenied { dimension, .. }) if dimension == "workspace_paths"
    ));

    // Widening expiry rejected.
    assert!(matches!(
        ev.derive_child_grant("g_parent", "g_bad_e", "c6", parent.clone(), Some(9_000)),
        Err(PolicyError::ScopeWideningDenied { dimension, .. }) if dimension == "expires_at_ms"
    ));

    // Cross-project child rejected.
    let mut cross_proj = parent;
    cross_proj.project_id = "proj-b".to_string();
    assert!(matches!(
        ev.derive_child_grant("g_parent", "g_bad_proj", "c7", cross_proj, Some(4_000)),
        Err(PolicyError::CrossProjectDenied { .. })
    ));
}

#[test]
fn u05_destination_tightening_and_public_subtask_exfiltration_guard() {
    let mut ev = PolicyEvaluator::new(1).unwrap();
    ev.install_grant("g_t1", "task-restricted", base_dims("proj-a"), None)
        .unwrap();

    // Initially allowed to send to free-pool.example.
    assert!(matches!(
        ev.evaluate(&base_req("task-restricted", "proj-a"), 1_000),
        PolicyDecision::Allow { .. }
    ));

    // Read a local-only restricted file: allowed destinations tighten and permit_version bumps.
    let restricted_frag = ContextFragmentLabel {
        fragment_id: "frag-secret-spec".to_string(),
        project_id: "proj-a".to_string(),
        source_path: Some("src/internal_secret.rs".to_string()),
        sensitivity: DataSensitivity::Restricted,
        allowed_destinations: set_of(&["local"]),
        policy_version: 1,
        derived_from_task_id: None,
    };
    let tightened = ev
        .record_context_read("task-restricted", &restricted_frag)
        .unwrap();
    assert_eq!(tightened.allowed_destinations, set_of(&["local"]));
    assert!(tightened.permit_version >= 2);
    assert!(tightened.has_restricted_data);

    // Switching model to free-pool.example or paid.example is strictly rejected.
    assert!(matches!(
        ev.switch_model("task-restricted", "free-model", "free-pool.example"),
        Err(PolicyError::DestinationWideningDenied { .. })
    ));
    assert!(matches!(
        ev.switch_model("task-restricted", "paid-model", "paid.example"),
        Err(PolicyError::DestinationWideningDenied { .. })
    ));
    // Switching to local model still works.
    ev.switch_model("task-restricted", "local-coder", "local")
        .unwrap();

    // Even after starting a new attempt (retry), external send remains blocked!
    let retried = ev.start_new_attempt("task-restricted").unwrap();
    assert_eq!(retried.attempt_count, 2);
    assert_eq!(retried.allowed_destinations, set_of(&["local"]));
    assert!(matches!(
        ev.evaluate(&base_req("task-restricted", "proj-a"), 1_500),
        PolicyDecision::Deny {
            reason: PolicyDenyReason::RestrictedContextBlocksExternalSend { .. }
        }
    ));

    // Local operation still succeeds!
    let mut local_req = base_req("task-restricted", "proj-a");
    local_req.destination_domain = "local".to_string();
    local_req.is_external_send = false;
    local_req.cost_tier = PolicyCostTier::LocalOnly;
    assert!(matches!(
        ev.evaluate(&local_req, 1_500),
        PolicyDecision::Allow { .. }
    ));

    // Derived compiler diagnostic inherits restricted label and cannot sneak into public subtask.
    let diag_frag = ev
        .inherit_output_label("task-restricted", "frag-compile-err")
        .unwrap();
    assert_eq!(diag_frag.sensitivity, DataSensitivity::Restricted);
    assert_eq!(diag_frag.allowed_destinations, set_of(&["local"]));

    let public_frag = ContextFragmentLabel {
        fragment_id: "frag-public-api".to_string(),
        project_id: "proj-a".to_string(),
        source_path: Some("src/public_iface.rs".to_string()),
        sensitivity: DataSensitivity::Public,
        allowed_destinations: set_of(&["local", "free-pool.example"]),
        policy_version: 1,
        derived_from_task_id: None,
    };
    let template = IndependentPublicTemplate {
        template_id: "tmpl-public-fix".to_string(),
        parent_task_id: "task-restricted".to_string(),
        child_task_id: "task-public-child".to_string(),
        project_id: "proj-a".to_string(),
        allowed_destinations: set_of(&["free-pool.example"]),
        approved_fragment_ids: set_of(&["frag-public-api", "frag-compile-err", "frag-secret-spec"]),
        policy_version: 1,
    };

    // Attempting to include either restricted source or derived diagnostic fails.
    assert!(matches!(
        ev.build_public_independent_subtask(&template, &[public_frag.clone(), restricted_frag]),
        Err(PolicyError::RestrictedFragmentRejected { .. })
    ));
    assert!(matches!(
        ev.build_public_independent_subtask(&template, &[public_frag.clone(), diag_frag]),
        Err(PolicyError::RestrictedFragmentRejected { .. })
    ));

    // Clean public-only fragment succeeds with zero restricted fragments.
    let plan = ev
        .build_public_independent_subtask(&template, &[public_frag])
        .unwrap();
    assert_eq!(plan.approved_fragments.len(), 1);
    assert_eq!(plan.approved_fragments[0].fragment_id, "frag-public-api");
    assert!(
        plan.approved_fragments
            .iter()
            .all(|f| f.sensitivity == DataSensitivity::Public)
    );
}

#[test]
fn revocation_blocks_only_affected_task_and_dependents() {
    let mut ev = PolicyEvaluator::new(1).unwrap();
    ev.install_grant("g_a", "task-a", base_dims("proj-a"), None)
        .unwrap();
    ev.install_grant("g_b", "task-b", base_dims("proj-a"), None)
        .unwrap();
    ev.derive_child_grant("g_a", "g_a1", "task-a-child", base_dims("proj-a"), None)
        .unwrap();
    ev.derive_child_grant(
        "g_a1",
        "g_a2",
        "task-a-grandchild",
        base_dims("proj-a"),
        None,
    )
    .unwrap();

    // Prime cache for both affected and unaffected tasks.
    assert!(matches!(
        ev.evaluate(&base_req("task-a", "proj-a"), 100),
        PolicyDecision::Allow { .. }
    ));
    assert!(matches!(
        ev.evaluate(&base_req("task-b", "proj-a"), 100),
        PolicyDecision::Allow {
            reused_from_cache: false,
            ..
        }
    ));

    let report = ev.revoke_task_grant("task-a", "user revoked write access");
    assert_eq!(report.revoked_task_id, "task-a");
    assert!(
        report
            .blocked_dependents
            .contains(&"task-a-child".to_string())
    );
    assert!(
        report
            .blocked_dependents
            .contains(&"task-a-grandchild".to_string())
    );
    assert!(!report.blocked_dependents.contains(&"task-b".to_string()));

    // Affected chain is blocked.
    for tid in ["task-a", "task-a-child", "task-a-grandchild"] {
        assert!(ev.is_task_blocked(tid));
        assert!(matches!(
            ev.evaluate(&base_req(tid, "proj-a"), 200),
            PolicyDecision::Block { .. }
        ));
    }

    // Unaffected task-b continues AND keeps its cached grant reuse!
    assert!(!ev.is_task_blocked("task-b"));
    assert!(matches!(
        ev.evaluate(&base_req("task-b", "proj-a"), 200),
        PolicyDecision::Allow {
            reused_from_cache: true,
            prompt_required: false,
            ..
        }
    ));
}

#[test]
fn due_intent_crash_dedup_and_no_auto_consume_across_all_four_entry_kinds() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let kinds = [
        (DueEntryKind::Manual, "manual:cmd-1", TaskKind::Manual),
        (DueEntryKind::Scheduled, "sched:s1:1000", TaskKind::Schedule),
        (DueEntryKind::GoalLoop, "goal:g1:iter:1", TaskKind::GoalLoop),
        (DueEntryKind::Subtask, "subtask:parent:0", TaskKind::Manual),
    ];

    for (entry_kind, key, expected_task_kind) in kinds {
        let store = DueIntentStore::open(data_dir.clone()).unwrap();
        let tasks = TaskStore::open(data_dir.clone()).unwrap();
        let advances = Arc::new(AtomicUsize::new(0));
        let adv_c = Arc::clone(&advances);

        let req = EnqueueDueIntentRequest {
            intent_key: key.to_string(),
            entry_kind,
            title: format!("Run {}", entry_kind.as_str()),
            source_id: Some(format!("src-{}", entry_kind.as_str())),
            parent_task_id: (entry_kind == DueEntryKind::Subtask).then(|| "parent_1".to_string()),
            project_id: Some("proj-a".to_string()),
            session_id: Some("sess-1".to_string()),
            owner_id: Some("user-1".to_string()),
            due_at_ms: 1_000,
            payload: serde_json::json!({"kind": entry_kind.as_str(), "n": 1}),
        };

        // 1. Crash right after intent commit, before Task creation.
        let err1 = store.record_and_dispatch(
            req.clone(),
            &tasks,
            Some(DueCrashPoint::AfterIntentCommitBeforeTask),
            |_| {
                adv_c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            1_001,
        );
        assert!(err1.is_err());
        assert_eq!(advances.load(Ordering::SeqCst), 0);

        // 2. Reopen MUST NOT auto-consume pending intent.
        drop(store);
        drop(tasks);
        let reopened_store = DueIntentStore::open(data_dir.clone()).unwrap();
        let reopened_tasks = TaskStore::open(data_dir.clone()).unwrap();
        let pending = reopened_store.pending_intents();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].intent_key, key);
        assert_eq!(pending[0].status, DueIntentStatus::Pending);
        let count_for_key_before = reopened_tasks
            .list_tasks(None, None, None)
            .into_iter()
            .filter(|t| t.create_event_id.as_deref() == Some(&format!("due-intent:{key}")))
            .count();
        assert_eq!(count_for_key_before, 0);

        // 3. Duplicate due delivery + crash after Task commit before advancing schedule.
        let adv_c2 = Arc::clone(&advances);
        let err2 = reopened_store.record_and_dispatch(
            req.clone(),
            &reopened_tasks,
            Some(DueCrashPoint::AfterTaskCreateBeforeScheduleAdvance),
            |_| {
                adv_c2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            1_002,
        );
        assert!(err2.is_err());
        assert_eq!(advances.load(Ordering::SeqCst), 0);

        // 4. Reopen again: still NOT auto-advanced, still exactly 1 logical Task.
        drop(reopened_store);
        drop(reopened_tasks);
        let reopened2 = DueIntentStore::open(data_dir.clone()).unwrap();
        let tasks2 = TaskStore::open(data_dir.clone()).unwrap();
        assert_eq!(reopened2.pending_intents().len(), 0);
        assert_eq!(reopened2.unadvanced_materialized_intents().len(), 1);
        let created_tasks: Vec<_> = tasks2
            .list_tasks(None, None, None)
            .into_iter()
            .filter(|t| t.create_event_id.as_deref() == Some(&format!("due-intent:{key}")))
            .collect();
        assert_eq!(created_tasks.len(), 1);
        let first_task_id = created_tasks[0].id.clone();

        // 5. Explicit reconcile advances schedule once and deduplicates Task.
        let adv_c3 = Arc::clone(&advances);
        let outcome = reopened2
            .reconcile_intent(
                key,
                &tasks2,
                |_| {
                    adv_c3.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                1_003,
            )
            .unwrap();
        assert_eq!(outcome.task.id, first_task_id);
        assert_eq!(outcome.task.kind, expected_task_kind);
        assert!(outcome.task_deduplicated);
        assert!(outcome.schedule_advanced_now);
        assert_eq!(outcome.intent.status, DueIntentStatus::Dispatched);
        assert_eq!(advances.load(Ordering::SeqCst), 1);

        // 6. Another duplicate due delivery is a total no-op (same Task, no second advance).
        let adv_c4 = Arc::clone(&advances);
        let dup = reopened2
            .record_and_dispatch(
                req.clone(),
                &tasks2,
                None,
                |_| {
                    adv_c4.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                1_004,
            )
            .unwrap();
        assert_eq!(dup.task.id, first_task_id);
        assert!(dup.task_deduplicated);
        assert!(!dup.schedule_advanced_now);
        assert_eq!(advances.load(Ordering::SeqCst), 1);

        // 7. Conflicting payload under the same intent_key fails closed.
        let mut conflicting = req;
        conflicting.payload = serde_json::json!({"kind": "tampered"});
        assert!(reopened2.enqueue(conflicting, 1_005).is_err());

        // Verify total logical tasks for this intent_key is strictly 1.
        let total_for_key = tasks2
            .list_tasks(None, None, None)
            .into_iter()
            .filter(|t| t.create_event_id.as_deref() == Some(&format!("due-intent:{key}")))
            .count();
        assert_eq!(total_for_key, 1);
    }
}

#[test]
fn due_intent_worker_dispatch_is_policy_gated() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let store = DueIntentStore::open(data_dir.clone()).unwrap();
    let tasks = TaskStore::open(data_dir).unwrap();
    let mut policy = PolicyEvaluator::new(1).unwrap();
    policy
        .install_grant("g_w", "worker-task", base_dims("proj-a"), None)
        .unwrap();

    let req = EnqueueDueIntentRequest {
        intent_key: "sched:gated:1".to_string(),
        entry_kind: DueEntryKind::Scheduled,
        title: "Policy-gated scheduled job".to_string(),
        source_id: Some("sched-1".to_string()),
        parent_task_id: None,
        project_id: Some("proj-a".to_string()),
        session_id: None,
        owner_id: None,
        due_at_ms: 2_000,
        payload: serde_json::json!({"op": "check"}),
    };

    // Denied policy keeps intent durably Pending without creating a Task.
    let mut bad_req = base_req("worker-task", "proj-a");
    bad_req.cost_tier = PolicyCostTier::PaidTier;
    let denied = store.dispatch_with_policy(
        req.clone(),
        &tasks,
        &mut policy,
        &bad_req,
        |_| Ok(()),
        2_001,
    );
    assert!(denied.is_err());
    assert_eq!(store.pending_intents().len(), 1);
    assert_eq!(tasks.list_tasks(None, None, None).len(), 0);

    // Allowed policy dispatches the already-committed intent into exactly one Task.
    let ok = store
        .dispatch_with_policy(
            req,
            &tasks,
            &mut policy,
            &base_req("worker-task", "proj-a"),
            |_| Ok(()),
            2_002,
        )
        .unwrap();
    assert_eq!(ok.intent.status, DueIntentStatus::Dispatched);
    assert_eq!(store.pending_intents().len(), 0);
    assert_eq!(tasks.list_tasks(None, None, None).len(), 1);
}
