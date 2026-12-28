//! Standalone acceptance tests for Synoe V1.1.2 S02 four-path routing (L01 & L02).

#[path = "../src/synoe_paths.rs"]
mod synoe_paths;

use synoe_paths::*;

fn default_constraints() -> SynoeHardConstraints {
    SynoeHardConstraints {
        host_allows_writes: true,
        project_allows_light_direct_edit: true,
        task_spec_requires_isolation: false,
        task_spec_forbids_autonomous: false,
        require_stronger_isolation: false,
        require_full_verification: false,
        stop_requested: false,
    }
}

fn default_auth() -> SynoeAuthorizationSnapshot {
    SynoeAuthorizationSnapshot {
        policy_version: "policy.v1".to_string(),
        allow_read: true,
        allow_direct_workspace_edit: true,
        allow_isolated_worktree_write: true,
        allow_directed_test: true,
        allow_full_verification: true,
        allow_autonomous_run: true,
        allow_protected_risk_changes: false,
        has_valid_budget: true,
        has_recovery_policy: true,
        has_checkpoint_lease_policy: true,
        data_egress_allowed: true,
        authorized_paths: vec!["src".to_string()],
        model_route_ready: true,
    }
}

fn default_concurrency() -> SynoeConcurrencySnapshot {
    SynoeConcurrencySnapshot {
        active_writers_on_targets: vec![],
        multi_agent_requested: false,
        workspace_has_unprotected_user_edits: false,
        can_verify_write_precondition: true,
    }
}

fn base_request(
    task_id: &str,
    intent: SynoePathIntent,
    scope: SynoeChangeScope,
) -> SynoePathEvaluationRequest {
    SynoePathEvaluationRequest {
        task_id: task_id.to_string(),
        attempt_id: "att-1".to_string(),
        intent,
        scope,
        auth: default_auth(),
        risk: SynoeRiskSignals::default(),
        concurrency: default_concurrency(),
        constraints: default_constraints(),
    }
}

fn single_file_copy_scope() -> SynoeChangeScope {
    SynoeChangeScope {
        target_clarity: SynoeTargetClarity::Known,
        target_paths: vec!["src/ui/save_button.rs".to_string()],
        module_count: 1,
        estimated_changed_lines: 2,
        reversible: true,
        touches_shared_interface: false,
        shared_interface_changes: vec![],
    }
}

fn base_ledger(current_path: SynoeExecutionPath) -> SynoeTaskContinuityLedger {
    SynoeTaskContinuityLedger {
        task_id: "task-continuity-1".to_string(),
        attempt_id: "att-7".to_string(),
        current_path,
        spent_tokens: 1_250,
        spent_model_calls: 2,
        auto_retry_count: 1,
        policy_version: "policy.v1".to_string(),
        allowed_destinations: vec!["local-free-endpoint".to_string()],
        completed_op_ids: vec!["op-read-1".to_string(), "op-diff-2".to_string()],
        candidate_digest: Some("sha256:deadbeef".to_string()),
    }
}

fn base_observation() -> SynoeMidFlightObservation {
    SynoeMidFlightObservation {
        observed_paths: vec!["src/ui/save_button.rs".to_string()],
        shared_interface_changes: vec![],
        added_writers: vec![],
        new_risk_signals: SynoeRiskSignals::default(),
        newly_detected_unattended: false,
        requires_executor_or_model_change: false,
        requires_rework: false,
        only_verification_scope_changed: false,
        current_auth: default_auth(),
        constraints: default_constraints(),
    }
}

fn has_reason(decision: &SynoePathDecision, code: SynoeReasonCode) -> bool {
    decision.reasons.iter().any(|r| r.code == code)
}

fn has_missing(decision: &SynoePathDecision, req: SynoeAuthorizationRequirement) -> bool {
    decision
        .missing_authorizations
        .iter()
        .any(|m| m.requirement == req)
}

fn assert_continuity_preserved(
    ledger: &SynoeTaskContinuityLedger,
    decision: &SynoeEscalationDecision,
) {
    assert_eq!(decision.preserved_task_id, ledger.task_id);
    assert_eq!(decision.preserved_attempt_id, ledger.attempt_id);
    assert_eq!(decision.preserved_spent_tokens, ledger.spent_tokens);
    assert_eq!(
        decision.preserved_spent_model_calls,
        ledger.spent_model_calls
    );
    assert_eq!(decision.preserved_auto_retry_count, ledger.auto_retry_count);
    assert_eq!(decision.preserved_policy_version, ledger.policy_version);
    assert_eq!(
        decision.preserved_allowed_destinations,
        ledger.allowed_destinations
    );
    assert_eq!(decision.preserved_completed_op_ids, ledger.completed_op_ids);
    assert_eq!(decision.preserved_candidate_digest, ledger.candidate_digest);
    assert_eq!(decision.extra_planner_model_calls, 0);
}

#[test]
fn l01_four_fixed_inputs_on_same_project() {
    // 1. Read-only explain -> InstantChat, write_permitted=false, zero planner calls.
    let read_req = base_request(
        "l01-explain",
        SynoePathIntent {
            kind: SynoeIntentKind::QueryOrExplain,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: true,
            needs_readonly_tools: true,
        },
        SynoeChangeScope {
            target_clarity: SynoeTargetClarity::Known,
            target_paths: vec![],
            module_count: 0,
            estimated_changed_lines: 0,
            reversible: true,
            touches_shared_interface: false,
            shared_interface_changes: vec![],
        },
    );
    let read_dec = evaluate_synoe_path(&read_req);
    assert_eq!(read_dec.path, SynoeExecutionPath::InstantChat);
    assert_eq!(read_dec.path.as_str(), "instant_chat");
    assert_eq!(read_dec.path.rank(), 0);
    assert!(!read_dec.path.requires_isolated_worktree());
    assert!(!read_dec.path.requires_axon_orchestration());
    assert!(!read_dec.path.requires_persistent_checkpoint());
    assert_eq!(read_dec.action_mode, SynoePathActionMode::ReadOnly);
    assert!(!read_dec.write_permitted);
    assert!(read_dec.egress_permitted);
    assert_eq!(read_dec.extra_planner_model_calls, 0);
    assert!(!read_dec.component_plan.planner.enabled);
    assert!(read_dec.component_plan.memory_recall.enabled);
    assert!(read_dec.component_plan.tools.enabled);
    assert!(has_reason(&read_dec, SynoeReasonCode::ReadOnlyQuery));

    // 2a. Single-place copy change ("把保存按钮改成保存草稿") WITH direct edit auth.
    let light_req = base_request(
        "l01-copy-direct",
        SynoePathIntent {
            kind: SynoeIntentKind::ScopedEdit,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    let light_dec = evaluate_synoe_path(&light_req);
    assert_eq!(light_dec.path, SynoeExecutionPath::LightDev);
    assert_eq!(light_dec.path.as_str(), "light_dev");
    assert_eq!(light_dec.path.rank(), 1);
    assert!(!light_dec.path.requires_isolated_worktree());
    assert!(!light_dec.path.requires_axon_orchestration());
    assert!(!light_dec.path.requires_persistent_checkpoint());
    assert_eq!(
        light_dec.action_mode,
        SynoePathActionMode::ControlledDirectEdit
    );
    assert!(light_dec.write_permitted);
    assert!(light_dec.egress_permitted);
    assert_eq!(light_dec.extra_planner_model_calls, 0);
    assert!(!light_dec.component_plan.planner.enabled);
    assert!(!light_dec.component_plan.isolation.enabled);
    assert!(light_dec.component_plan.verification.enabled);
    assert!(has_reason(
        &light_dec,
        SynoeReasonCode::LightDevControlledDirectEdit
    ));

    // 2b. Single-place copy change WITHOUT direct edit auth -> PatchPreviewOnly.
    let mut preview_req = light_req.clone();
    preview_req.task_id = "l01-copy-preview".to_string();
    preview_req.auth.allow_direct_workspace_edit = false;
    let preview_dec = evaluate_synoe_path(&preview_req);
    assert_eq!(preview_dec.path, SynoeExecutionPath::LightDev);
    assert_eq!(
        preview_dec.action_mode,
        SynoePathActionMode::PatchPreviewOnly
    );
    assert!(!preview_dec.write_permitted);
    assert!(preview_dec.egress_permitted);
    assert_eq!(preview_dec.extra_planner_model_calls, 0);
    assert!(has_missing(
        &preview_dec,
        SynoeAuthorizationRequirement::DirectWorkspaceEdit
    ));
    assert!(has_reason(
        &preview_dec,
        SynoeReasonCode::LightDevPatchPreviewOnly
    ));

    // 3. Public interface change -> CollaborativeDev, isolated worktree, stop-before-write trigger.
    let mut iface_scope = single_file_copy_scope();
    iface_scope.touches_shared_interface = true;
    iface_scope.shared_interface_changes = vec![
        SynoeSharedInterfaceChange {
            interface_name: "SaveService".to_string(),
            file_path: "src/api/save.rs".to_string(),
            symbol: "save_document".to_string(),
            kind: SynoeSharedInterfaceKind::PublicApi,
            impacted_callers: vec!["src/ui/save_button.rs".to_string()],
        },
        SynoeSharedInterfaceChange {
            interface_name: "StorageTrait".to_string(),
            file_path: "src/traits.rs".to_string(),
            symbol: "persist".to_string(),
            kind: SynoeSharedInterfaceKind::SharedTrait,
            impacted_callers: vec!["src/store.rs".to_string()],
        },
        SynoeSharedInterfaceChange {
            interface_name: "SavePayloadV1".to_string(),
            file_path: "src/proto.rs".to_string(),
            symbol: "SavePayload".to_string(),
            kind: SynoeSharedInterfaceKind::ProtocolSchema,
            impacted_callers: vec![],
        },
        SynoeSharedInterfaceChange {
            interface_name: "0001_drafts".to_string(),
            file_path: "src/migrations/0001.sql".to_string(),
            symbol: "drafts".to_string(),
            kind: SynoeSharedInterfaceKind::DbMigration,
            impacted_callers: vec![],
        },
        SynoeSharedInterfaceChange {
            interface_name: "main_entry".to_string(),
            file_path: "src/main.rs".to_string(),
            symbol: "main".to_string(),
            kind: SynoeSharedInterfaceKind::SharedEntry,
            impacted_callers: vec![],
        },
        SynoeSharedInterfaceChange {
            interface_name: "app_config".to_string(),
            file_path: "src/config.rs".to_string(),
            symbol: "Config".to_string(),
            kind: SynoeSharedInterfaceKind::ConfigContract,
            impacted_callers: vec![],
        },
    ];
    let iface_req = base_request(
        "l01-iface",
        SynoePathIntent {
            kind: SynoeIntentKind::ScopedEdit,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        iface_scope,
    );
    let iface_dec = evaluate_synoe_path(&iface_req);
    assert_eq!(iface_dec.path, SynoeExecutionPath::CollaborativeDev);
    assert_eq!(iface_dec.path.as_str(), "collaborative_dev");
    assert_eq!(iface_dec.path.rank(), 2);
    assert!(iface_dec.path.requires_isolated_worktree());
    assert!(iface_dec.path.requires_axon_orchestration());
    assert!(!iface_dec.path.requires_persistent_checkpoint());
    assert_eq!(
        iface_dec.action_mode,
        SynoePathActionMode::IsolatedCollaborativeExecution
    );
    assert!(iface_dec.write_permitted);
    assert_eq!(iface_dec.shared_interface_changes.len(), 6);
    assert!(iface_dec.escalation_triggers.iter().any(|t| t.kind
        == SynoeEscalationTriggerKind::SharedInterfaceChange
        && t.requires_stop_before_write));
    assert_eq!(
        iface_dec.telemetry_record.upgraded_from,
        Some(SynoeExecutionPath::LightDev)
    );
    assert!(iface_dec.component_plan.planner.enabled);
    assert!(iface_dec.component_plan.isolation.enabled);
    assert!(has_reason(
        &iface_dec,
        SynoeReasonCode::CollaborativeIsolatedExecution
    ));

    // 4. Unattended goal even with 1-line 1-file diff -> NEVER downgraded to LightDev.
    let mut tiny_scope = single_file_copy_scope();
    tiny_scope.estimated_changed_lines = 1;
    let auto_req = base_request(
        "l01-unattended-tiny",
        SynoePathIntent {
            kind: SynoeIntentKind::UnattendedGoal,
            user_present: false,
            requires_unattended_continuation: true,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        tiny_scope,
    );
    let auto_dec = evaluate_synoe_path(&auto_req);
    assert_eq!(auto_dec.path, SynoeExecutionPath::LongRunningAutonomous);
    assert_eq!(auto_dec.path.as_str(), "long_running_autonomous");
    assert_eq!(auto_dec.path.rank(), 3);
    assert!(auto_dec.path.requires_isolated_worktree());
    assert!(auto_dec.path.requires_axon_orchestration());
    assert!(auto_dec.path.requires_persistent_checkpoint());
    assert_eq!(
        auto_dec.action_mode,
        SynoePathActionMode::AutonomousManagedExecution
    );
    assert!(auto_dec.write_permitted);
    assert!(auto_dec.egress_permitted);
    assert_eq!(auto_dec.extra_planner_model_calls, 0);
    assert!(has_reason(
        &auto_dec,
        SynoeReasonCode::UnattendedGoalSelected
    ));
    assert!(has_reason(
        &auto_dec,
        SynoeReasonCode::UserNotPresentRequiresAutonomous
    ));
    assert!(has_reason(
        &auto_dec,
        SynoeReasonCode::AutonomousManagedExecution
    ));
}

#[test]
fn l01_negative_and_security_counterexamples() {
    // Read-only without egress -> egress_permitted=false, write_permitted=false.
    let mut no_egress_read = base_request(
        "neg-read-no-egress",
        SynoePathIntent {
            kind: SynoeIntentKind::QueryOrExplain,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    no_egress_read.auth.data_egress_allowed = false;
    no_egress_read.auth.model_route_ready = false;
    let d = evaluate_synoe_path(&no_egress_read);
    assert_eq!(d.path, SynoeExecutionPath::InstantChat);
    assert!(!d.write_permitted);
    assert!(!d.egress_permitted);
    assert!(has_missing(&d, SynoeAuthorizationRequirement::DataEgress));
    assert!(has_reason(&d, SynoeReasonCode::ModelRouteNotReady));

    // Read-only with multi-role investigation -> CollaborativeDev, write_permitted=false.
    let multi_role_read = base_request(
        "neg-read-multirole",
        SynoePathIntent {
            kind: SynoeIntentKind::QueryOrExplain,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: true,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        SynoeChangeScope {
            target_clarity: SynoeTargetClarity::Known,
            target_paths: vec![],
            module_count: 0,
            estimated_changed_lines: 0,
            reversible: true,
            touches_shared_interface: false,
            shared_interface_changes: vec![],
        },
    );
    let d = evaluate_synoe_path(&multi_role_read);
    assert_eq!(d.path, SynoeExecutionPath::CollaborativeDev);
    assert_eq!(d.action_mode, SynoePathActionMode::ReadOnly);
    assert!(!d.write_permitted);
    assert!(has_reason(&d, SynoeReasonCode::MultiRoleInvestigation));

    // Read auth missing -> BlockedPendingAction.
    let mut no_read = multi_role_read;
    no_read.auth.allow_read = false;
    let d = evaluate_synoe_path(&no_read);
    assert_eq!(d.action_mode, SynoePathActionMode::BlockedPendingAction);
    assert!(!d.write_permitted);
    assert!(!d.egress_permitted);
    assert!(has_missing(
        &d,
        SynoeAuthorizationRequirement::ReadWorkspace
    ));
    assert!(has_reason(&d, SynoeReasonCode::ReadAuthorizationMissing));

    // Uncertain target scope -> ReadOnlyLocateAndPreview, write_permitted=false.
    let mut uncertain = base_request(
        "neg-uncertain",
        SynoePathIntent {
            kind: SynoeIntentKind::ScopedEdit,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    uncertain.scope.target_clarity = SynoeTargetClarity::Uncertain;
    uncertain.constraints.require_full_verification = true;
    let d = evaluate_synoe_path(&uncertain);
    assert_eq!(d.path, SynoeExecutionPath::LightDev);
    assert_eq!(d.action_mode, SynoePathActionMode::ReadOnlyLocateAndPreview);
    assert!(!d.write_permitted);
    assert!(has_reason(&d, SynoeReasonCode::TargetUncertain));
    assert!(has_reason(&d, SynoeReasonCode::FullVerificationRequested));

    // Unprotected user edits / unverifiable precondition / project & host write bans -> PatchPreviewOnly.
    let mut guarded = base_request(
        "neg-guards",
        SynoePathIntent {
            kind: SynoeIntentKind::ScopedEdit,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    guarded.concurrency.workspace_has_unprotected_user_edits = true;
    guarded.concurrency.can_verify_write_precondition = false;
    guarded.constraints.project_allows_light_direct_edit = false;
    guarded.constraints.host_allows_writes = false;
    let d = evaluate_synoe_path(&guarded);
    assert_eq!(d.path, SynoeExecutionPath::LightDev);
    assert_eq!(d.action_mode, SynoePathActionMode::PatchPreviewOnly);
    assert!(!d.write_permitted);
    assert!(has_reason(&d, SynoeReasonCode::UnprotectedUserEditsPresent));
    assert!(has_reason(
        &d,
        SynoeReasonCode::WritePreconditionUnverifiable
    ));
    assert!(has_reason(
        &d,
        SynoeReasonCode::ProjectDisallowsLightDirectEdit
    ));
    assert!(has_reason(&d, SynoeReasonCode::HostDisallowsWrites));

    // Out-of-scope, `..` traversal, Windows backslash, sibling prefix -> blocked.
    for bad_path in [
        "Cargo.toml",
        "src/../Cargo.toml",
        r"src\..\secrets\key.pem",
        "src_other/main.rs",
    ] {
        let mut req = base_request(
            "neg-bad-path",
            SynoePathIntent {
                kind: SynoeIntentKind::ScopedEdit,
                user_present: true,
                requires_unattended_continuation: false,
                requires_multi_role_investigation: false,
                needs_memory_recall: false,
                needs_readonly_tools: false,
            },
            single_file_copy_scope(),
        );
        req.scope.target_paths = vec![bad_path.to_string()];
        let d = evaluate_synoe_path(&req);
        assert_eq!(
            d.action_mode,
            SynoePathActionMode::BlockedPendingAction,
            "path={bad_path}"
        );
        assert!(!d.write_permitted, "path={bad_path}");
        assert!(!d.egress_permitted, "path={bad_path}");
        assert!(has_missing(
            &d,
            SynoeAuthorizationRequirement::PathWriteScope
        ));
        assert!(has_reason(&d, SynoeReasonCode::PathOutOfAuthorizedScope));
        assert!(
            d.escalation_triggers
                .iter()
                .any(|t| t.kind == SynoeEscalationTriggerKind::UnauthorizedPathExpansion)
        );
    }

    // stop_requested -> immediate BlockedPendingAction, write=false, egress=false.
    let mut stop_req = base_request(
        "neg-stop",
        SynoePathIntent {
            kind: SynoeIntentKind::ScopedEdit,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    stop_req.constraints.stop_requested = true;
    let d = evaluate_synoe_path(&stop_req);
    assert_eq!(d.action_mode, SynoePathActionMode::BlockedPendingAction);
    assert!(!d.write_permitted);
    assert!(!d.egress_permitted);
    assert!(has_reason(&d, SynoeReasonCode::StopRequested));
    assert!(
        d.escalation_triggers
            .iter()
            .any(|t| t.kind == SynoeEscalationTriggerKind::StopRequested)
    );

    // Missing budget blocks LightDev, CollaborativeDev, and LongRunningAutonomous.
    let mut no_budget = base_request(
        "neg-no-budget",
        SynoePathIntent {
            kind: SynoeIntentKind::ScopedEdit,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    no_budget.auth.has_valid_budget = false;
    let d = evaluate_synoe_path(&no_budget);
    assert_eq!(d.action_mode, SynoePathActionMode::BlockedPendingAction);
    assert!(!d.write_permitted);
    assert!(!d.egress_permitted);
    assert!(has_missing(&d, SynoeAuthorizationRequirement::ValidBudget));
    assert!(has_reason(&d, SynoeReasonCode::BudgetInvalidOrMissing));

    // Autonomous missing every required policy/auth reports exact missing_authorizations.
    let mut auto_missing = base_request(
        "neg-auto-missing",
        SynoePathIntent {
            kind: SynoeIntentKind::UnattendedGoal,
            user_present: false,
            requires_unattended_continuation: true,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    auto_missing.constraints.task_spec_forbids_autonomous = true;
    auto_missing.auth.allow_autonomous_run = false;
    auto_missing.auth.has_valid_budget = false;
    auto_missing.auth.has_recovery_policy = false;
    auto_missing.auth.has_checkpoint_lease_policy = false;
    auto_missing.auth.allow_isolated_worktree_write = false;
    let d = evaluate_synoe_path(&auto_missing);
    assert_eq!(d.path, SynoeExecutionPath::LongRunningAutonomous);
    assert_eq!(d.action_mode, SynoePathActionMode::BlockedPendingAction);
    assert!(!d.write_permitted);
    assert!(!d.egress_permitted);
    assert!(has_reason(
        &d,
        SynoeReasonCode::AutonomousForbiddenByTaskSpec
    ));
    assert!(has_missing(
        &d,
        SynoeAuthorizationRequirement::AutonomousExecution
    ));
    assert!(has_missing(&d, SynoeAuthorizationRequirement::ValidBudget));
    assert!(has_missing(
        &d,
        SynoeAuthorizationRequirement::RecoveryPolicy
    ));
    assert!(has_missing(
        &d,
        SynoeAuthorizationRequirement::CheckpointAndLeasePolicy
    ));
    assert!(has_missing(
        &d,
        SynoeAuthorizationRequirement::IsolatedWorktreeWrite
    ));

    // High-privilege risk signals block when !allow_protected_risk_changes.
    type RiskMutator = fn(&mut SynoeRiskSignals);
    let high_priv_cases: [(&str, RiskMutator); 5] = [
        ("permissions", |r| r.touches_permissions = true),
        ("credentials", |r| r.touches_credentials = true),
        ("lockfile", |r| r.touches_dependencies_or_lockfile = true),
        ("migration", |r| r.touches_db_migration = true),
        ("baseline_tests", |r| r.touches_baseline_tests_or_ci = true),
    ];
    for (name, setter) in high_priv_cases {
        let mut req = base_request(
            name,
            SynoePathIntent {
                kind: SynoeIntentKind::ScopedEdit,
                user_present: true,
                requires_unattended_continuation: false,
                requires_multi_role_investigation: false,
                needs_memory_recall: false,
                needs_readonly_tools: false,
            },
            single_file_copy_scope(),
        );
        setter(&mut req.risk);
        assert!(req.risk.has_any());
        assert!(req.risk.has_high_privilege_risk());
        let d = evaluate_synoe_path(&req);
        assert_eq!(d.path, SynoeExecutionPath::CollaborativeDev, "case={name}");
        assert_eq!(
            d.action_mode,
            SynoePathActionMode::BlockedPendingAction,
            "case={name}"
        );
        assert!(!d.write_permitted, "case={name}");
        assert!(!d.egress_permitted, "case={name}");
        assert!(has_missing(
            &d,
            SynoeAuthorizationRequirement::ProtectedRiskChange
        ));
        assert!(has_reason(&d, SynoeReasonCode::RiskBoundaryTouched));
        assert!(has_reason(
            &d,
            SynoeReasonCode::ProtectedRiskChangeUnauthorized
        ));
    }

    // Non-high-privilege risk signals still escalate to CollaborativeDev.
    let mut non_hp = base_request(
        "neg-non-hp-risk",
        SynoePathIntent {
            kind: SynoeIntentKind::CrossModuleChange,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    non_hp.risk.touches_build_config = true;
    non_hp.risk.touches_shared_protocol = true;
    non_hp.risk.touches_shared_entry_or_manifest = true;
    non_hp.scope.reversible = false;
    non_hp.constraints.task_spec_requires_isolation = true;
    non_hp.constraints.require_stronger_isolation = true;
    non_hp.concurrency.multi_agent_requested = true;
    non_hp.concurrency.active_writers_on_targets = vec![SynoeActiveWriter {
        writer_id: "w-1".to_string(),
        path: "src/ui/save_button.rs".to_string(),
        worktree_id: "wt-other".to_string(),
    }];
    non_hp.scope.module_count = 2;
    non_hp.scope.estimated_changed_lines = SYNOE_LIGHT_DEV_MAX_CHANGED_LINES + 1;
    non_hp.scope.target_paths = vec![
        "src/a.rs".to_string(),
        "src/b.rs".to_string(),
        "src/c.rs".to_string(),
        "src/d.rs".to_string(),
    ];
    assert!(non_hp.risk.has_any());
    assert!(!non_hp.risk.has_high_privilege_risk());
    let d = evaluate_synoe_path(&non_hp);
    assert_eq!(d.path, SynoeExecutionPath::CollaborativeDev);
    assert_eq!(
        d.action_mode,
        SynoePathActionMode::IsolatedCollaborativeExecution
    );
    assert!(d.write_permitted);
    assert!(has_reason(&d, SynoeReasonCode::CrossModuleIntentSelected));
    assert!(has_reason(&d, SynoeReasonCode::TaskSpecRequiresIsolation));
    assert!(has_reason(&d, SynoeReasonCode::StrongerIsolationRequested));
    assert!(has_reason(&d, SynoeReasonCode::IrreversibleChange));
    assert!(has_reason(&d, SynoeReasonCode::MultiAgentRequested));
    assert!(has_reason(
        &d,
        SynoeReasonCode::ActiveParallelWriterDetected
    ));
    assert!(has_reason(&d, SynoeReasonCode::ScopeExceedsLightFileLimit));
    assert!(has_reason(
        &d,
        SynoeReasonCode::ScopeExceedsLightModuleLimit
    ));
    assert!(has_reason(&d, SynoeReasonCode::ScopeExceedsLightLineLimit));
    assert!(
        d.escalation_triggers
            .iter()
            .any(|t| t.kind == SynoeEscalationTriggerKind::IrreversibleChange)
    );
    assert!(
        d.escalation_triggers
            .iter()
            .any(|t| t.kind == SynoeEscalationTriggerKind::ParallelWriterAdded)
    );
    assert!(
        d.escalation_triggers
            .iter()
            .any(|t| t.kind == SynoeEscalationTriggerKind::StrongerIsolationRequested)
    );
    assert!(
        d.escalation_triggers
            .iter()
            .any(|t| t.kind == SynoeEscalationTriggerKind::ScopeExceedsLightLimit)
    );
}

#[test]
fn l02_midflight_escalation_and_continuity() {
    let ledger = base_ledger(SynoeExecutionPath::LightDev);

    // 1. Single-file copy edit expands to public interface -> stop_before_write, escalate, preserve ledger.
    let mut obs_iface = base_observation();
    obs_iface.shared_interface_changes = vec![SynoeSharedInterfaceChange {
        interface_name: "DraftApi".to_string(),
        file_path: "src/api.rs".to_string(),
        symbol: "save_draft".to_string(),
        kind: SynoeSharedInterfaceKind::PublicApi,
        impacted_callers: vec!["src/ui/save_button.rs".to_string()],
    }];
    let esc_iface = evaluate_synoe_midflight_escalation(&ledger, &obs_iface);
    assert!(esc_iface.should_escalate);
    assert!(esc_iface.stop_before_write);
    assert_eq!(esc_iface.from_path, SynoeExecutionPath::LightDev);
    assert_eq!(esc_iface.to_path, SynoeExecutionPath::CollaborativeDev);
    assert_eq!(esc_iface.rule_version, SYNOE_PATH_RULE_VERSION);
    assert!(!esc_iface.can_reuse_candidate);
    assert!(esc_iface.requires_new_attempt);
    assert_eq!(esc_iface.shared_interface_changes.len(), 1);
    assert!(esc_iface.triggers.iter().any(|t| t.kind
        == SynoeEscalationTriggerKind::SharedInterfaceChange
        && t.requires_stop_before_write));
    assert!(
        esc_iface
            .reasons
            .iter()
            .any(|r| r.code == SynoeReasonCode::MidFlightEscalationTriggered)
    );
    assert_eq!(
        esc_iface.telemetry_record.upgraded_from,
        Some(SynoeExecutionPath::LightDev)
    );
    assert_continuity_preserved(&ledger, &esc_iface);

    // 2. Parallel writer added on target file -> stop_before_write, escalate.
    let mut obs_writer = base_observation();
    obs_writer.added_writers = vec![SynoeActiveWriter {
        writer_id: "agent-peer".to_string(),
        path: "src/ui/save_button.rs".to_string(),
        worktree_id: "wt-2".to_string(),
    }];
    let esc_writer = evaluate_synoe_midflight_escalation(&ledger, &obs_writer);
    assert!(esc_writer.should_escalate);
    assert!(esc_writer.stop_before_write);
    assert_eq!(esc_writer.to_path, SynoeExecutionPath::CollaborativeDev);
    assert!(!esc_writer.can_reuse_candidate);
    assert!(esc_writer.requires_new_attempt);
    assert!(
        esc_writer
            .triggers
            .iter()
            .any(|t| t.kind == SynoeEscalationTriggerKind::ParallelWriterAdded)
    );
    assert_continuity_preserved(&ledger, &esc_writer);

    // 3a. Verification-scope-only change -> reuse candidate, NO new attempt.
    let mut obs_verify_only = base_observation();
    obs_verify_only.only_verification_scope_changed = true;
    let esc_verify = evaluate_synoe_midflight_escalation(&ledger, &obs_verify_only);
    assert!(!esc_verify.should_escalate);
    assert!(!esc_verify.stop_before_write);
    assert_eq!(esc_verify.to_path, SynoeExecutionPath::LightDev);
    assert!(esc_verify.can_reuse_candidate);
    assert!(!esc_verify.requires_new_attempt);
    assert!(
        esc_verify
            .reasons
            .iter()
            .any(|r| r.code == SynoeReasonCode::VerificationScopeOnlyChanged)
    );
    assert!(
        esc_verify
            .reasons
            .iter()
            .any(|r| r.code == SynoeReasonCode::CandidateReused)
    );
    assert!(
        esc_verify
            .reasons
            .iter()
            .any(|r| r.code == SynoeReasonCode::MidFlightNoEscalation)
    );
    assert_continuity_preserved(&ledger, &esc_verify);

    // 3b. Executor/model change OR rework -> cannot reuse candidate, requires new attempt.
    let mut obs_exec = obs_verify_only.clone();
    obs_exec.requires_executor_or_model_change = true;
    let esc_exec = evaluate_synoe_midflight_escalation(&ledger, &obs_exec);
    assert!(!esc_exec.can_reuse_candidate);
    assert!(esc_exec.requires_new_attempt);
    assert!(
        esc_exec
            .reasons
            .iter()
            .any(|r| r.code == SynoeReasonCode::ExecutorOrModelChangeRequired)
    );
    assert!(
        esc_exec
            .reasons
            .iter()
            .any(|r| r.code == SynoeReasonCode::NewAttemptRequired)
    );
    assert_continuity_preserved(&ledger, &esc_exec);

    let mut obs_rework = obs_verify_only;
    obs_rework.requires_rework = true;
    let esc_rework = evaluate_synoe_midflight_escalation(&ledger, &obs_rework);
    assert!(!esc_rework.can_reuse_candidate);
    assert!(esc_rework.requires_new_attempt);
    assert!(
        esc_rework
            .reasons
            .iter()
            .any(|r| r.code == SynoeReasonCode::ReworkRequired)
    );
    assert_continuity_preserved(&ledger, &esc_rework);

    // 4. Mid-flight transition to unattended execution without autonomous auth.
    let mut obs_auto = base_observation();
    obs_auto.newly_detected_unattended = true;
    obs_auto.current_auth.allow_autonomous_run = false;
    obs_auto.current_auth.has_valid_budget = false;
    obs_auto.current_auth.has_recovery_policy = false;
    obs_auto.current_auth.has_checkpoint_lease_policy = false;
    obs_auto.current_auth.allow_isolated_worktree_write = false;
    obs_auto.constraints.task_spec_forbids_autonomous = true;
    let esc_auto = evaluate_synoe_midflight_escalation(&ledger, &obs_auto);
    assert!(esc_auto.should_escalate);
    assert!(esc_auto.stop_before_write);
    assert_eq!(esc_auto.to_path, SynoeExecutionPath::LongRunningAutonomous);
    assert!(!esc_auto.can_reuse_candidate);
    assert!(esc_auto.requires_new_attempt);
    assert!(
        esc_auto
            .missing_authorizations
            .iter()
            .any(|m| m.requirement == SynoeAuthorizationRequirement::AutonomousExecution)
    );
    assert!(
        esc_auto
            .missing_authorizations
            .iter()
            .any(|m| m.requirement == SynoeAuthorizationRequirement::ValidBudget)
    );
    assert!(
        esc_auto
            .missing_authorizations
            .iter()
            .any(|m| m.requirement == SynoeAuthorizationRequirement::RecoveryPolicy)
    );
    assert!(
        esc_auto
            .missing_authorizations
            .iter()
            .any(|m| m.requirement == SynoeAuthorizationRequirement::CheckpointAndLeasePolicy)
    );
    assert!(
        esc_auto
            .missing_authorizations
            .iter()
            .any(|m| m.requirement == SynoeAuthorizationRequirement::IsolatedWorktreeWrite)
    );
    assert_continuity_preserved(&ledger, &esc_auto);
}

#[test]
fn deterministic_replay_telemetry_hygiene_and_descriptor() {
    let req = base_request(
        "replay-task",
        SynoePathIntent {
            kind: SynoeIntentKind::ScopedEdit,
            user_present: true,
            requires_unattended_continuation: false,
            requires_multi_role_investigation: false,
            needs_memory_recall: false,
            needs_readonly_tools: false,
        },
        single_file_copy_scope(),
    );
    let d1 = evaluate_synoe_path(&req);
    let d2 = evaluate_synoe_path(&req);
    let j1 = serde_json::to_string(&d1).expect("serialize decision 1");
    let j2 = serde_json::to_string(&d2).expect("serialize decision 2");
    assert_eq!(j1, j2);
    assert_eq!(d1.rule_version, SYNOE_PATH_RULE_VERSION);

    // §14.8 telemetry hygiene: strictly metadata only, no prompt/source/secret fields.
    let telemetry_val = serde_json::to_value(&d1.telemetry_record).expect("serialize telemetry");
    let obj = telemetry_val
        .as_object()
        .expect("telemetry must be JSON object");
    assert_eq!(obj.len(), 9);
    for forbidden_key in [
        "prompt",
        "prompt_text",
        "source_code",
        "code",
        "content",
        "api_key",
        "credential",
        "credentials",
        "secret",
    ] {
        assert!(!obj.contains_key(forbidden_key), "found {forbidden_key}");
    }
    assert_eq!(d1.telemetry_record.task_id, "replay-task");
    assert_eq!(d1.telemetry_record.attempt_id, "att-1");
    assert_eq!(d1.telemetry_record.policy_version, "policy.v1");
    assert_eq!(d1.telemetry_record.extra_planner_model_calls, 0);
    assert!(!d1.telemetry_record.hit_reason_codes.is_empty());

    // Touch all remaining public enum variants and fields for exhaustive coverage.
    let all_dims = [
        SynoeDecisionDimension::HardConstraint,
        SynoeDecisionDimension::Intent,
        SynoeDecisionDimension::Authorization,
        SynoeDecisionDimension::Risk,
        SynoeDecisionDimension::Concurrency,
        SynoeDecisionDimension::Scope,
        SynoeDecisionDimension::Continuity,
    ];
    assert_eq!(all_dims.len(), 7);
    assert_eq!(d1.reasons[0].dimension, SynoeDecisionDimension::Scope);
    assert!(!d1.reasons[0].summary.is_empty());
    assert!(!d1.reasons[0].clause.is_empty());
    assert!(!d1.component_plan.planner.reason.is_empty());
    assert!(!d1.component_plan.memory_recall.reason.is_empty());
    assert!(!d1.component_plan.tools.reason.is_empty());
    assert!(!d1.component_plan.isolation.reason.is_empty());
    assert!(!d1.component_plan.verification.reason.is_empty());

    // Exercise §14.4 module descriptor.
    let desc = synoe_paths_module_descriptor();
    assert_eq!(desc.module_name, "synoe_paths");
    assert_eq!(desc.rule_version, SYNOE_PATH_RULE_VERSION);
    assert_eq!(desc.arch_doc_version, SYNOE_ARCH_DOC_VERSION);
    assert!(!desc.core_responsibility.is_empty());
    assert!(!desc.boundary.is_empty());
    assert_eq!(desc.single_owner, "soma-core::synoe_paths");
    assert!(!desc.allowed_callers.is_empty());
    assert!(!desc.failure_modes.is_empty());
    assert!(!desc.recovery_rollback.is_empty());
    assert!(desc.test_suite.contains("synoe_paths_e2e.rs"));
    assert_eq!(SYNOE_LIGHT_DEV_MAX_FILES, 3);
    assert_eq!(SYNOE_LIGHT_DEV_MAX_CHANGED_LINES, 120);
}
