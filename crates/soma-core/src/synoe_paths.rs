//! Synoe V1.1.2 four-path deterministic local routing and mid-flight escalation.
//!
//! # Module Self-Description (§14.4 & §20.3)
//!
//! - **Module name**: `synoe_paths` (`crates/soma-core/src/synoe_paths.rs`)
//! - **Core responsibility**: Deterministic, zero-model-call evaluation of which of the four
//!   Synoe V1.1.2 execution paths (`InstantChat`, `LightDev`, `CollaborativeDev`,
//!   `LongRunningAutonomous`) governs a task request (§10.1, §10.6), plus pre-write mid-flight
//!   escalation evaluation that preserves task identity, budget ledger, retry counters, policy
//!   version, destination allow-lists, and completed operation IDs (L02, §10.6).
//! - **Boundary**: Pure rule evaluation only. No filesystem IO, network access, database writes,
//!   process spawning, model calls, or `unsafe` code. `SynoeExecutionPath` is strictly a task
//!   attribute and MUST NOT be merged into `TaskPhase` (§8.3). All path routing produces
//!   `extra_planner_model_calls == 0` (§10.6, §14.8).
//! - **Single owner**: Soma core routing policy (`soma-core::synoe_paths`); authoritative
//!   authorization facts and budget ledgers remain owned by Policy / control store (§2.2, §14.1).
//! - **Allowed callers**: Soma task ingress/pre-flight checks, controlled interactive edit
//!   pre-write gate (§10.7), and offline/unit/e2e acceptance harnesses.
//! - **Inputs & outputs**:
//!   - `evaluate_synoe_path(&SynoePathEvaluationRequest) -> SynoePathDecision`
//!   - `evaluate_synoe_midflight_escalation(&SynoeTaskContinuityLedger, &SynoeMidFlightObservation) -> SynoeEscalationDecision`
//!   - `synoe_paths_module_descriptor() -> SynoePathModuleDescriptor`
//! - **Failure modes**:
//!   - Missing read/write/autonomous/budget/recovery/checkpoint/risk authorizations → fail-closed
//!     `BlockedPendingAction` with exact `missing_authorizations` and `write_permitted = false`.
//!   - Stop requested → immediate `BlockedPendingAction` with `write_permitted = false` and
//!     `egress_permitted = false`.
//!   - Path traversal (`..`), NUL byte, root mismatch, or sibling-prefix bypass outside
//!     `authorized_paths` → blocked with `PathWriteScope` missing authorization.
//!   - Uncertain target scope → `ReadOnlyLocateAndPreview` with `write_permitted = false`.
//!   - Direct-edit guard failure (host/project policy, missing auth, unprotected user edits,
//!     unverifiable write precondition) → `PatchPreviewOnly` with `write_permitted = false`.
//!   - Mid-flight interface/writer/risk/scope/unattended change → `stop_before_write = true`
//!     without widening destinations or resetting ledger counters.
//! - **Recovery & rollback**: Pure stateless module; rolling back removes or reverts the module
//!   without migrating persisted data. Callers handle task pausing, incremental authorization
//!   requests, and `Attempt` creation according to the returned decision.
//! - **Test suite**: Embedded unit tests (`#[cfg(test)] mod tests`) and standalone acceptance
//!   suite `crates/soma-core/tests/synoe_paths_e2e.rs` (L01 & L02, determinism, §14.8 hygiene).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Deterministic rule version stamped onto every routing and escalation decision.
pub const SYNOE_PATH_RULE_VERSION: &str = "synoe.paths.v1.1.2-r1";

/// Architecture specification version implemented by this module.
pub const SYNOE_ARCH_DOC_VERSION: &str = "V1.1.2";

/// Maximum distinct normalized files allowed on the `LightDev` path.
pub const SYNOE_LIGHT_DEV_MAX_FILES: usize = 3;

/// Maximum estimated changed lines allowed on the `LightDev` path.
pub const SYNOE_LIGHT_DEV_MAX_CHANGED_LINES: usize = 120;

/// The four Synoe V1.1.2 execution paths (§10.1).
///
/// Strictly a task attribute; MUST NOT be merged into `TaskPhase` (§8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SynoeExecutionPath {
    /// Read-only chat, follow-up, explanation, or optional history recall.
    InstantChat,
    /// User-present, known-target, small, reversible local edit.
    LightDev,
    /// Cross-module, shared-interface, risk-boundary, or multi-writer/multi-agent work.
    CollaborativeDev,
    /// Unattended, scheduled, or long-running goal execution with checkpoints and leases.
    LongRunningAutonomous,
}

impl SynoeExecutionPath {
    /// Stable lowercase identifier for telemetry and audit logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstantChat => "instant_chat",
            Self::LightDev => "light_dev",
            Self::CollaborativeDev => "collaborative_dev",
            Self::LongRunningAutonomous => "long_running_autonomous",
        }
    }

    /// Monotonic privilege/orchestration rank (higher = stronger orchestration & guards).
    pub const fn rank(self) -> u8 {
        match self {
            Self::InstantChat => 0,
            Self::LightDev => 1,
            Self::CollaborativeDev => 2,
            Self::LongRunningAutonomous => 3,
        }
    }

    /// Whether write execution on this path requires an isolated Git worktree.
    pub const fn requires_isolated_worktree(self) -> bool {
        matches!(self, Self::CollaborativeDev | Self::LongRunningAutonomous)
    }

    /// Whether this path requires Axon multi-role / dependency orchestration.
    pub const fn requires_axon_orchestration(self) -> bool {
        matches!(self, Self::CollaborativeDev | Self::LongRunningAutonomous)
    }

    /// Whether this path requires persistent checkpoints and lease recovery.
    pub const fn requires_persistent_checkpoint(self) -> bool {
        matches!(self, Self::LongRunningAutonomous)
    }
}

/// Concrete action mode permitted after evaluating hard constraints and authorizations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoePathActionMode {
    /// Read-only response or investigation; zero writes permitted.
    ReadOnly,
    /// Target or impact is uncertain; locate files and optionally preview a patch only.
    ReadOnlyLocateAndPreview,
    /// Scoped edit is eligible for `LightDev`, but direct workspace edit is not permitted.
    PatchPreviewOnly,
    /// Scoped edit permitted via controlled, precondition-checked direct file edit (§10.7).
    ControlledDirectEdit,
    /// Isolated worktree execution under Axon orchestration.
    IsolatedCollaborativeExecution,
    /// Managed autonomous execution with checkpoints, recovery, and lease policies.
    AutonomousManagedExecution,
    /// Hard-blocked pending stop resolution, authorization grant, or policy satisfaction.
    BlockedPendingAction,
}

/// Host, project, and task-spec hard constraints evaluated before intent and scope (§10.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeHardConstraints {
    pub host_allows_writes: bool,
    pub project_allows_light_direct_edit: bool,
    pub task_spec_requires_isolation: bool,
    pub task_spec_forbids_autonomous: bool,
    pub require_stronger_isolation: bool,
    pub require_full_verification: bool,
    pub stop_requested: bool,
}

/// Coarse user intent category supplied to the local deterministic router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoeIntentKind {
    QueryOrExplain,
    ScopedEdit,
    CrossModuleChange,
    UnattendedGoal,
}

/// Intent and presence metadata for path selection (§10.1, §10.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoePathIntent {
    pub kind: SynoeIntentKind,
    pub user_present: bool,
    pub requires_unattended_continuation: bool,
    pub requires_multi_role_investigation: bool,
    pub needs_memory_recall: bool,
    pub needs_readonly_tools: bool,
}

/// Whether the edit target and impact range are reliably known before writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoeTargetClarity {
    Known,
    Uncertain,
}

/// Category of shared contract impacted by a proposed or observed change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoeSharedInterfaceKind {
    PublicApi,
    SharedTrait,
    ProtocolSchema,
    DbMigration,
    SharedEntry,
    ConfigContract,
}

/// Structured description of a shared interface change surfaced before writing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeSharedInterfaceChange {
    pub interface_name: String,
    pub file_path: String,
    pub symbol: String,
    pub kind: SynoeSharedInterfaceKind,
    pub impacted_callers: Vec<String>,
}

/// Expected change scope; scope size is evaluated last per §10.6.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeChangeScope {
    pub target_clarity: SynoeTargetClarity,
    pub target_paths: Vec<String>,
    pub module_count: usize,
    pub estimated_changed_lines: usize,
    pub reversible: bool,
    pub touches_shared_interface: bool,
    pub shared_interface_changes: Vec<SynoeSharedInterfaceChange>,
}

/// Immutable snapshot of Policy authorization and runtime readiness for the decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeAuthorizationSnapshot {
    pub policy_version: String,
    pub allow_read: bool,
    pub allow_direct_workspace_edit: bool,
    pub allow_isolated_worktree_write: bool,
    pub allow_directed_test: bool,
    pub allow_full_verification: bool,
    pub allow_autonomous_run: bool,
    pub allow_protected_risk_changes: bool,
    pub has_valid_budget: bool,
    pub has_recovery_policy: bool,
    pub has_checkpoint_lease_policy: bool,
    pub data_egress_allowed: bool,
    pub authorized_paths: Vec<String>,
    pub model_route_ready: bool,
}

/// Risk boundary flags that require pre-write stopping and escalation (§10.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SynoeRiskSignals {
    pub touches_permissions: bool,
    pub touches_credentials: bool,
    pub touches_dependencies_or_lockfile: bool,
    pub touches_build_config: bool,
    pub touches_db_migration: bool,
    pub touches_shared_protocol: bool,
    pub touches_baseline_tests_or_ci: bool,
    pub touches_shared_entry_or_manifest: bool,
}

impl SynoeRiskSignals {
    /// Returns `true` if any risk boundary signal is active.
    pub const fn has_any(&self) -> bool {
        self.touches_permissions
            || self.touches_credentials
            || self.touches_dependencies_or_lockfile
            || self.touches_build_config
            || self.touches_db_migration
            || self.touches_shared_protocol
            || self.touches_baseline_tests_or_ci
            || self.touches_shared_entry_or_manifest
    }

    /// Returns `true` if a protected high-privilege risk boundary is touched that
    /// requires explicit `allow_protected_risk_changes` authorization.
    pub const fn has_high_privilege_risk(&self) -> bool {
        self.touches_permissions
            || self.touches_credentials
            || self.touches_dependencies_or_lockfile
            || self.touches_db_migration
            || self.touches_baseline_tests_or_ci
    }
}

/// An active writer holding or modifying a target path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeActiveWriter {
    pub writer_id: String,
    pub path: String,
    pub worktree_id: String,
}

/// Concurrency and precondition snapshot for safe edit evaluation (§10.6, §10.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeConcurrencySnapshot {
    pub active_writers_on_targets: Vec<SynoeActiveWriter>,
    pub multi_agent_requested: bool,
    pub workspace_has_unprotected_user_edits: bool,
    pub can_verify_write_precondition: bool,
}

/// Complete local input to [`evaluate_synoe_path`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoePathEvaluationRequest {
    pub task_id: String,
    pub attempt_id: String,
    pub intent: SynoePathIntent,
    pub scope: SynoeChangeScope,
    pub auth: SynoeAuthorizationSnapshot,
    pub risk: SynoeRiskSignals,
    pub concurrency: SynoeConcurrencySnapshot,
    pub constraints: SynoeHardConstraints,
}

/// Evaluation dimension corresponding to the §10.6 decision order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoeDecisionDimension {
    HardConstraint,
    Intent,
    Authorization,
    Risk,
    Concurrency,
    Scope,
    Continuity,
}

/// Deterministic machine-readable reason code for every rule branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoeReasonCode {
    StopRequested,
    ReadAuthorizationMissing,
    AutonomousForbiddenByTaskSpec,
    ReadOnlyQuery,
    MultiRoleInvestigation,
    UnattendedGoalSelected,
    UserNotPresentRequiresAutonomous,
    HostDisallowsWrites,
    ProjectDisallowsLightDirectEdit,
    DirectEditAuthorizationMissing,
    IsolatedWorktreeAuthorizationMissing,
    PathOutOfAuthorizedScope,
    BudgetInvalidOrMissing,
    DataEgressDisallowed,
    AutonomousAuthorizationMissing,
    RecoveryPolicyMissing,
    CheckpointLeasePolicyMissing,
    ProtectedRiskChangeUnauthorized,
    ModelRouteNotReady,
    RiskBoundaryTouched,
    SharedInterfaceChanged,
    ActiveParallelWriterDetected,
    MultiAgentRequested,
    UnprotectedUserEditsPresent,
    WritePreconditionUnverifiable,
    IrreversibleChange,
    TaskSpecRequiresIsolation,
    StrongerIsolationRequested,
    FullVerificationRequested,
    TargetUncertain,
    ScopeExceedsLightFileLimit,
    ScopeExceedsLightLineLimit,
    ScopeExceedsLightModuleLimit,
    CrossModuleIntentSelected,
    LightDevControlledDirectEdit,
    LightDevPatchPreviewOnly,
    CollaborativeIsolatedExecution,
    AutonomousManagedExecution,
    VerificationScopeOnlyChanged,
    ExecutorOrModelChangeRequired,
    ReworkRequired,
    MidFlightEscalationTriggered,
    MidFlightNoEscalation,
    CandidateReused,
    NewAttemptRequired,
}

/// Human- and machine-readable rationale attached to a routing decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeDecisionReason {
    pub code: SynoeReasonCode,
    pub dimension: SynoeDecisionDimension,
    pub summary: String,
    pub clause: String,
}

/// Specific authorization or policy capability missing for the requested action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoeAuthorizationRequirement {
    ReadWorkspace,
    DirectWorkspaceEdit,
    IsolatedWorktreeWrite,
    PathWriteScope,
    ValidBudget,
    DataEgress,
    AutonomousExecution,
    RecoveryPolicy,
    CheckpointAndLeasePolicy,
    ProtectedRiskChange,
}

/// Missing authorization record surfaced to the caller / pending-action queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeMissingAuthorization {
    pub requirement: SynoeAuthorizationRequirement,
    pub resource: Option<String>,
    pub reason: String,
}

/// Condition that triggers stopping before write and/or escalating path rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SynoeEscalationTriggerKind {
    SharedInterfaceChange,
    ParallelWriterAdded,
    RiskBoundaryTouched,
    ScopeExceedsLightLimit,
    IrreversibleChange,
    UnattendedContinuation,
    StrongerIsolationRequested,
    UnauthorizedPathExpansion,
    StopRequested,
}

/// Detailed escalation trigger entry explaining why a stop or upgrade fired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeEscalationTrigger {
    pub kind: SynoeEscalationTriggerKind,
    pub summary: String,
    pub target_path: Option<String>,
    pub requires_stop_before_write: bool,
}

/// Activation state and rationale for a single runtime component (§14.8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeComponentActivation {
    pub enabled: bool,
    pub reason: String,
}

/// Per-component activation plan recording what is enabled or skipped and why (§14.8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeComponentActivationPlan {
    pub planner: SynoeComponentActivation,
    pub memory_recall: SynoeComponentActivation,
    pub tools: SynoeComponentActivation,
    pub isolation: SynoeComponentActivation,
    pub verification: SynoeComponentActivation,
}

/// Privacy-safe routing telemetry record (§14.8).
///
/// Contains strictly NO prompt text, NO source code content, and NO credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeRoutingTelemetryRecord {
    pub task_id: String,
    pub attempt_id: String,
    pub path: SynoeExecutionPath,
    pub upgraded_from: Option<SynoeExecutionPath>,
    pub rule_version: String,
    pub policy_version: String,
    pub hit_reason_codes: Vec<SynoeReasonCode>,
    pub extra_planner_model_calls: u32,
    pub components: SynoeComponentActivationPlan,
}

/// Output of [`evaluate_synoe_path`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoePathDecision {
    pub path: SynoeExecutionPath,
    pub action_mode: SynoePathActionMode,
    pub rule_version: String,
    pub reasons: Vec<SynoeDecisionReason>,
    pub missing_authorizations: Vec<SynoeMissingAuthorization>,
    pub escalation_triggers: Vec<SynoeEscalationTrigger>,
    pub shared_interface_changes: Vec<SynoeSharedInterfaceChange>,
    pub write_permitted: bool,
    pub egress_permitted: bool,
    pub extra_planner_model_calls: u32,
    pub component_plan: SynoeComponentActivationPlan,
    pub telemetry_record: SynoeRoutingTelemetryRecord,
}

/// Persisted continuity ledger carried across mid-flight escalation checks (§10.6, L02).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeTaskContinuityLedger {
    pub task_id: String,
    pub attempt_id: String,
    pub current_path: SynoeExecutionPath,
    pub spent_tokens: u64,
    pub spent_model_calls: u32,
    pub auto_retry_count: u32,
    pub policy_version: String,
    pub allowed_destinations: Vec<String>,
    pub completed_op_ids: Vec<String>,
    pub candidate_digest: Option<String>,
}

/// Newly observed facts during execution evaluated before applying writes (§10.6, L02).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeMidFlightObservation {
    pub observed_paths: Vec<String>,
    pub shared_interface_changes: Vec<SynoeSharedInterfaceChange>,
    pub added_writers: Vec<SynoeActiveWriter>,
    pub new_risk_signals: SynoeRiskSignals,
    pub newly_detected_unattended: bool,
    pub requires_executor_or_model_change: bool,
    pub requires_rework: bool,
    pub only_verification_scope_changed: bool,
    pub current_auth: SynoeAuthorizationSnapshot,
    pub constraints: SynoeHardConstraints,
}

/// Output of [`evaluate_synoe_midflight_escalation`] preserving full task continuity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeEscalationDecision {
    pub should_escalate: bool,
    pub stop_before_write: bool,
    pub from_path: SynoeExecutionPath,
    pub to_path: SynoeExecutionPath,
    pub rule_version: String,
    pub triggers: Vec<SynoeEscalationTrigger>,
    pub reasons: Vec<SynoeDecisionReason>,
    pub missing_authorizations: Vec<SynoeMissingAuthorization>,
    pub shared_interface_changes: Vec<SynoeSharedInterfaceChange>,
    pub preserved_task_id: String,
    pub preserved_attempt_id: String,
    pub preserved_spent_tokens: u64,
    pub preserved_spent_model_calls: u32,
    pub preserved_auto_retry_count: u32,
    pub preserved_policy_version: String,
    pub preserved_allowed_destinations: Vec<String>,
    pub preserved_completed_op_ids: Vec<String>,
    pub preserved_candidate_digest: Option<String>,
    pub can_reuse_candidate: bool,
    pub requires_new_attempt: bool,
    pub extra_planner_model_calls: u32,
    pub telemetry_record: SynoeRoutingTelemetryRecord,
}

/// Structured §14.4 module self-description returned by [`synoe_paths_module_descriptor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoePathModuleDescriptor {
    pub module_name: &'static str,
    pub rule_version: &'static str,
    pub arch_doc_version: &'static str,
    pub core_responsibility: &'static str,
    pub boundary: &'static str,
    pub single_owner: &'static str,
    pub allowed_callers: Vec<&'static str>,
    pub failure_modes: Vec<&'static str>,
    pub recovery_rollback: &'static str,
    pub test_suite: &'static str,
}

/// Returns the §14.4 / §20.3 self-descriptor for `synoe_paths`.
pub fn synoe_paths_module_descriptor() -> SynoePathModuleDescriptor {
    SynoePathModuleDescriptor {
        module_name: "synoe_paths",
        rule_version: SYNOE_PATH_RULE_VERSION,
        arch_doc_version: SYNOE_ARCH_DOC_VERSION,
        core_responsibility: "Pure deterministic four-path routing (InstantChat, LightDev, CollaborativeDev, LongRunningAutonomous) and pre-write mid-flight escalation with continuity preservation.",
        boundary: "No IO, network, DB, process spawning, model/planner calls, or unsafe code. SynoeExecutionPath is a task attribute, separate from TaskPhase.",
        single_owner: "soma-core::synoe_paths",
        allowed_callers: vec![
            "soma-core task ingress and pre-flight router",
            "controlled interactive edit pre-write gate (§10.7)",
            "offline L01/L02 verification harnesses",
        ],
        failure_modes: vec![
            "stop_requested immediately blocks writes and egress",
            "missing read/write/autonomous/budget/recovery/checkpoint/risk authorizations yield BlockedPendingAction",
            "unauthorized, traversal (..), NUL, or sibling-prefix paths yield PathWriteScope block",
            "uncertain target scope yields ReadOnlyLocateAndPreview with write_permitted=false",
            "direct-edit guard failures yield PatchPreviewOnly with write_permitted=false",
            "mid-flight boundary expansion sets stop_before_write=true and preserves ledger continuity",
        ],
        recovery_rollback: "Stateless pure evaluation; revert module file cleanly without data migration. Callers pause affected task and request incremental grants or open a new Attempt when required.",
        test_suite: "crates/soma-core/src/synoe_paths.rs::tests and crates/soma-core/tests/synoe_paths_e2e.rs",
    }
}

/// Evaluates the execution path and permitted action mode strictly following §10.6 order:
/// 1. Hard constraints (including `stop_requested` and read gate)
/// 2. Intent / write eligibility / user presence
/// 3. Reversibility / risk / shared interface / concurrency
/// 4. Target clarity
/// 5. Scope size (files / modules / changed lines)
pub fn evaluate_synoe_path(req: &SynoePathEvaluationRequest) -> SynoePathDecision {
    let mut reasons = Vec::new();
    let mut missing_authorizations = Vec::new();
    let mut escalation_triggers = Vec::new();
    let shared_interface_changes = req.scope.shared_interface_changes.clone();

    let is_unattended_intent = req.intent.kind == SynoeIntentKind::UnattendedGoal
        || req.intent.requires_unattended_continuation
        || (!req.intent.user_present && req.intent.kind != SynoeIntentKind::QueryOrExplain);

    let initial_classified_path = if is_unattended_intent {
        SynoeExecutionPath::LongRunningAutonomous
    } else if req.intent.kind == SynoeIntentKind::QueryOrExplain {
        if req.intent.requires_multi_role_investigation || req.concurrency.multi_agent_requested {
            SynoeExecutionPath::CollaborativeDev
        } else {
            SynoeExecutionPath::InstantChat
        }
    } else if req.intent.kind == SynoeIntentKind::CrossModuleChange {
        SynoeExecutionPath::CollaborativeDev
    } else {
        SynoeExecutionPath::LightDev
    };

    // 1. Hard constraints first (§10.6).
    if req.constraints.stop_requested {
        push_reason(
            &mut reasons,
            SynoeReasonCode::StopRequested,
            SynoeDecisionDimension::HardConstraint,
            "Stop requested; blocking all writes and egress.",
            "§8.5 / §10.6",
        );
        escalation_triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::StopRequested,
            summary: "Task stop requested before action".to_string(),
            target_path: None,
            requires_stop_before_write: true,
        });
        let component_plan = disabled_component_plan("stopped by hard constraint");
        return build_path_decision(
            req,
            initial_classified_path,
            None,
            SynoePathActionMode::BlockedPendingAction,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            false,
            false,
            component_plan,
        );
    }

    if !req.auth.allow_read {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ReadAuthorizationMissing,
            SynoeDecisionDimension::Authorization,
            "Workspace read permission is missing.",
            "§9.1 / §10.6",
        );
        missing_authorizations.push(SynoeMissingAuthorization {
            requirement: SynoeAuthorizationRequirement::ReadWorkspace,
            resource: None,
            reason: "Read authorization is required before routing or inspecting workspace files."
                .to_string(),
        });
        let component_plan = disabled_component_plan("blocked due to missing read authorization");
        return build_path_decision(
            req,
            initial_classified_path,
            None,
            SynoePathActionMode::BlockedPendingAction,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            false,
            false,
            component_plan,
        );
    }

    if !req.auth.data_egress_allowed {
        push_reason(
            &mut reasons,
            SynoeReasonCode::DataEgressDisallowed,
            SynoeDecisionDimension::Authorization,
            "Data egress is disallowed by authorization snapshot; egress_permitted=false.",
            "§9.4 / §9.5",
        );
        missing_authorizations.push(SynoeMissingAuthorization {
            requirement: SynoeAuthorizationRequirement::DataEgress,
            resource: None,
            reason: "External model data egress is not permitted for this task.".to_string(),
        });
    }

    if !req.auth.model_route_ready {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ModelRouteNotReady,
            SynoeDecisionDimension::Authorization,
            "Approved model route is not currently ready.",
            "§10.5",
        );
    }

    if req.constraints.require_full_verification {
        push_reason(
            &mut reasons,
            SynoeReasonCode::FullVerificationRequested,
            SynoeDecisionDimension::HardConstraint,
            "Hard constraint requires full verification.",
            "§10.6 / §10.7",
        );
    }

    // 2. Intent / write eligibility / user presence (§10.6).
    if is_unattended_intent {
        if req.intent.kind == SynoeIntentKind::UnattendedGoal
            || req.intent.requires_unattended_continuation
        {
            push_reason(
                &mut reasons,
                SynoeReasonCode::UnattendedGoalSelected,
                SynoeDecisionDimension::Intent,
                "Task requires unattended or long-running autonomous continuation; never downgraded to LightDev.",
                "§10.1 / §10.6",
            );
        }
        if !req.intent.user_present {
            push_reason(
                &mut reasons,
                SynoeReasonCode::UserNotPresentRequiresAutonomous,
                SynoeDecisionDimension::Intent,
                "User is not present; edit work cannot execute as interactive LightDev.",
                "§10.1 / §10.6",
            );
        }
        escalation_triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::UnattendedContinuation,
            summary: "Task requires unattended continuation under autonomous management"
                .to_string(),
            target_path: None,
            requires_stop_before_write: !req.auth.allow_autonomous_run,
        });

        let wants_write = req.intent.kind != SynoeIntentKind::QueryOrExplain
            || !req.scope.target_paths.is_empty()
            || req.scope.estimated_changed_lines > 0;

        let mut hard_blocked = false;

        if req.constraints.task_spec_forbids_autonomous {
            push_reason(
                &mut reasons,
                SynoeReasonCode::AutonomousForbiddenByTaskSpec,
                SynoeDecisionDimension::HardConstraint,
                "Task spec forbids autonomous execution.",
                "§10.6",
            );
            hard_blocked = true;
        }

        if wants_write && !req.constraints.host_allows_writes {
            push_reason(
                &mut reasons,
                SynoeReasonCode::HostDisallowsWrites,
                SynoeDecisionDimension::HardConstraint,
                "Host disallows writes for this task.",
                "§10.6",
            );
            hard_blocked = true;
        }

        if !req.auth.allow_autonomous_run {
            push_reason(
                &mut reasons,
                SynoeReasonCode::AutonomousAuthorizationMissing,
                SynoeDecisionDimension::Authorization,
                "Autonomous execution authorization is missing.",
                "§10.6 / §11.1",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::AutonomousExecution,
                resource: None,
                reason: "Explicit autonomous run authorization is required.".to_string(),
            });
            hard_blocked = true;
        }
        if !req.auth.has_valid_budget {
            push_reason(
                &mut reasons,
                SynoeReasonCode::BudgetInvalidOrMissing,
                SynoeDecisionDimension::Authorization,
                "Valid budget reservation/policy is required for autonomous execution.",
                "§6.4 / §10.6",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::ValidBudget,
                resource: None,
                reason: "A valid budget limit is required before autonomous execution.".to_string(),
            });
            hard_blocked = true;
        }
        if !req.auth.has_recovery_policy {
            push_reason(
                &mut reasons,
                SynoeReasonCode::RecoveryPolicyMissing,
                SynoeDecisionDimension::Authorization,
                "Recovery policy is missing for autonomous execution.",
                "§10.6 / §11.3",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::RecoveryPolicy,
                resource: None,
                reason: "Recovery policy must be configured for unattended execution.".to_string(),
            });
            hard_blocked = true;
        }
        if !req.auth.has_checkpoint_lease_policy {
            push_reason(
                &mut reasons,
                SynoeReasonCode::CheckpointLeasePolicyMissing,
                SynoeDecisionDimension::Authorization,
                "Checkpoint and lease policy is missing for autonomous execution.",
                "§10.1 / §11.2",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::CheckpointAndLeasePolicy,
                resource: None,
                reason:
                    "Persistent checkpoint and lease policy is required for unattended execution."
                        .to_string(),
            });
            hard_blocked = true;
        }
        if wants_write && !req.auth.allow_isolated_worktree_write {
            push_reason(
                &mut reasons,
                SynoeReasonCode::IsolatedWorktreeAuthorizationMissing,
                SynoeDecisionDimension::Authorization,
                "Isolated worktree write authorization is missing for autonomous edits.",
                "§10.1 / §10.7",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::IsolatedWorktreeWrite,
                resource: None,
                reason:
                    "Autonomous file modifications require isolated worktree write authorization."
                        .to_string(),
            });
            hard_blocked = true;
        }

        if wants_write
            && check_unauthorized_paths(
                &req.scope.target_paths,
                &req.auth.authorized_paths,
                &mut reasons,
                &mut missing_authorizations,
                &mut escalation_triggers,
            )
        {
            hard_blocked = true;
        }

        record_risk_signals(
            &req.risk,
            &req.auth,
            &mut reasons,
            &mut missing_authorizations,
            &mut escalation_triggers,
            &mut hard_blocked,
        );
        record_shared_interfaces(&req.scope, &mut reasons, &mut escalation_triggers);
        record_active_writers(
            &req.concurrency.active_writers_on_targets,
            &mut reasons,
            &mut escalation_triggers,
        );
        if !req.scope.reversible {
            push_reason(
                &mut reasons,
                SynoeReasonCode::IrreversibleChange,
                SynoeDecisionDimension::Risk,
                "Change is marked irreversible.",
                "§10.6",
            );
            escalation_triggers.push(SynoeEscalationTrigger {
                kind: SynoeEscalationTriggerKind::IrreversibleChange,
                summary: "Irreversible change requires heightened review before write".to_string(),
                target_path: None,
                requires_stop_before_write: true,
            });
        }

        let (action_mode, write_permitted, egress_permitted) = if hard_blocked {
            (SynoePathActionMode::BlockedPendingAction, false, false)
        } else {
            push_reason(
                &mut reasons,
                SynoeReasonCode::AutonomousManagedExecution,
                SynoeDecisionDimension::Continuity,
                "All autonomous execution guards satisfied.",
                "§10.1 / §10.6",
            );
            (
                SynoePathActionMode::AutonomousManagedExecution,
                wants_write,
                req.auth.data_egress_allowed,
            )
        };

        let component_plan = build_component_plan(
            SynoeExecutionPath::LongRunningAutonomous,
            action_mode,
            &req.intent,
            &req.constraints,
            &req.auth,
        );
        return build_path_decision(
            req,
            SynoeExecutionPath::LongRunningAutonomous,
            None,
            action_mode,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            write_permitted,
            egress_permitted,
            component_plan,
        );
    }

    // Read-only query intent.
    if req.intent.kind == SynoeIntentKind::QueryOrExplain {
        let multi_role =
            req.intent.requires_multi_role_investigation || req.concurrency.multi_agent_requested;
        if multi_role {
            if req.intent.requires_multi_role_investigation {
                push_reason(
                    &mut reasons,
                    SynoeReasonCode::MultiRoleInvestigation,
                    SynoeDecisionDimension::Intent,
                    "Read-only query requires multi-role investigation; routing to CollaborativeDev with zero write permission.",
                    "§10.1",
                );
            }
            if req.concurrency.multi_agent_requested {
                push_reason(
                    &mut reasons,
                    SynoeReasonCode::MultiAgentRequested,
                    SynoeDecisionDimension::Concurrency,
                    "Multi-agent coordination requested for read-only investigation.",
                    "§10.1 / §10.6",
                );
            }
            let component_plan = build_component_plan(
                SynoeExecutionPath::CollaborativeDev,
                SynoePathActionMode::ReadOnly,
                &req.intent,
                &req.constraints,
                &req.auth,
            );
            return build_path_decision(
                req,
                SynoeExecutionPath::CollaborativeDev,
                Some(SynoeExecutionPath::InstantChat),
                SynoePathActionMode::ReadOnly,
                reasons,
                missing_authorizations,
                escalation_triggers,
                shared_interface_changes,
                false,
                req.auth.data_egress_allowed,
                component_plan,
            );
        }

        push_reason(
            &mut reasons,
            SynoeReasonCode::ReadOnlyQuery,
            SynoeDecisionDimension::Intent,
            "Read-only query or explanation; InstantChat with write_permitted=false.",
            "§10.1 / §10.6",
        );
        let component_plan = build_component_plan(
            SynoeExecutionPath::InstantChat,
            SynoePathActionMode::ReadOnly,
            &req.intent,
            &req.constraints,
            &req.auth,
        );
        return build_path_decision(
            req,
            SynoeExecutionPath::InstantChat,
            None,
            SynoePathActionMode::ReadOnly,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            false,
            req.auth.data_egress_allowed,
            component_plan,
        );
    }

    // 3. Reversibility, risk, shared interface, concurrency (§10.6).
    let mut escalate_to_collaborative = false;
    let mut high_privilege_blocked = false;

    if req.intent.kind == SynoeIntentKind::CrossModuleChange {
        push_reason(
            &mut reasons,
            SynoeReasonCode::CrossModuleIntentSelected,
            SynoeDecisionDimension::Intent,
            "Cross-module change intent requires CollaborativeDev.",
            "§10.1",
        );
        escalate_to_collaborative = true;
    }

    if req.intent.requires_multi_role_investigation {
        push_reason(
            &mut reasons,
            SynoeReasonCode::MultiRoleInvestigation,
            SynoeDecisionDimension::Intent,
            "Multi-role investigation requires CollaborativeDev orchestration.",
            "§10.1",
        );
        escalate_to_collaborative = true;
    }

    if req.constraints.task_spec_requires_isolation {
        push_reason(
            &mut reasons,
            SynoeReasonCode::TaskSpecRequiresIsolation,
            SynoeDecisionDimension::HardConstraint,
            "Task spec requires isolated worktree execution.",
            "§10.6",
        );
        escalate_to_collaborative = true;
    }

    if req.constraints.require_stronger_isolation {
        push_reason(
            &mut reasons,
            SynoeReasonCode::StrongerIsolationRequested,
            SynoeDecisionDimension::HardConstraint,
            "Caller requested stronger isolation; escalating to CollaborativeDev.",
            "§10.6",
        );
        escalation_triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::StrongerIsolationRequested,
            summary: "Stronger isolation explicitly requested".to_string(),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_collaborative = true;
    }

    if !req.scope.reversible {
        push_reason(
            &mut reasons,
            SynoeReasonCode::IrreversibleChange,
            SynoeDecisionDimension::Risk,
            "Irreversible change cannot run on LightDev.",
            "§10.6",
        );
        escalation_triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::IrreversibleChange,
            summary: "Change is not reversible; escalate before writing".to_string(),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_collaborative = true;
    }

    if record_shared_interfaces(&req.scope, &mut reasons, &mut escalation_triggers) {
        escalate_to_collaborative = true;
    }

    if record_risk_signals(
        &req.risk,
        &req.auth,
        &mut reasons,
        &mut missing_authorizations,
        &mut escalation_triggers,
        &mut high_privilege_blocked,
    ) {
        escalate_to_collaborative = true;
    }

    if record_active_writers(
        &req.concurrency.active_writers_on_targets,
        &mut reasons,
        &mut escalation_triggers,
    ) {
        escalate_to_collaborative = true;
    }

    if req.concurrency.multi_agent_requested {
        push_reason(
            &mut reasons,
            SynoeReasonCode::MultiAgentRequested,
            SynoeDecisionDimension::Concurrency,
            "Multi-agent execution requested; escalating to CollaborativeDev.",
            "§10.1 / §10.6",
        );
        escalate_to_collaborative = true;
    }

    let unauthorized_path_found = check_unauthorized_paths(
        &req.scope.target_paths,
        &req.auth.authorized_paths,
        &mut reasons,
        &mut missing_authorizations,
        &mut escalation_triggers,
    );

    // 4. Target clarity (§10.6: before scope size).
    let target_uncertain = req.scope.target_clarity == SynoeTargetClarity::Uncertain;
    if target_uncertain {
        push_reason(
            &mut reasons,
            SynoeReasonCode::TargetUncertain,
            SynoeDecisionDimension::Scope,
            "Target clarity is uncertain; locate and preview only before writing.",
            "§10.6",
        );
    }

    // 5. Scope size last (§10.6).
    let distinct_files = unique_normalized_paths(&req.scope.target_paths);
    if distinct_files.len() > SYNOE_LIGHT_DEV_MAX_FILES {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ScopeExceedsLightFileLimit,
            SynoeDecisionDimension::Scope,
            &format!(
                "Target file count {} exceeds LightDev limit {}.",
                distinct_files.len(),
                SYNOE_LIGHT_DEV_MAX_FILES
            ),
            "§10.6",
        );
        escalation_triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::ScopeExceedsLightLimit,
            summary: format!(
                "Target file count {} exceeds limit {}",
                distinct_files.len(),
                SYNOE_LIGHT_DEV_MAX_FILES
            ),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_collaborative = true;
    }
    if req.scope.module_count > 1 {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ScopeExceedsLightModuleLimit,
            SynoeDecisionDimension::Scope,
            &format!(
                "Module count {} exceeds single-module LightDev scope.",
                req.scope.module_count
            ),
            "§10.6",
        );
        escalation_triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::ScopeExceedsLightLimit,
            summary: format!(
                "Module count {} exceeds LightDev limit 1",
                req.scope.module_count
            ),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_collaborative = true;
    }
    if req.scope.estimated_changed_lines > SYNOE_LIGHT_DEV_MAX_CHANGED_LINES {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ScopeExceedsLightLineLimit,
            SynoeDecisionDimension::Scope,
            &format!(
                "Estimated changed lines {} exceeds LightDev limit {}.",
                req.scope.estimated_changed_lines, SYNOE_LIGHT_DEV_MAX_CHANGED_LINES
            ),
            "§10.6",
        );
        escalation_triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::ScopeExceedsLightLimit,
            summary: format!(
                "Estimated changed lines {} exceeds limit {}",
                req.scope.estimated_changed_lines, SYNOE_LIGHT_DEV_MAX_CHANGED_LINES
            ),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_collaborative = true;
    }

    // Final decision assembly.
    if escalate_to_collaborative {
        let upgraded_from = if req.intent.kind == SynoeIntentKind::ScopedEdit {
            Some(SynoeExecutionPath::LightDev)
        } else {
            None
        };

        let mut blocked = unauthorized_path_found || high_privilege_blocked;

        if !req.constraints.host_allows_writes {
            push_reason(
                &mut reasons,
                SynoeReasonCode::HostDisallowsWrites,
                SynoeDecisionDimension::HardConstraint,
                "Host disallows writes for collaborative execution.",
                "§10.6",
            );
            blocked = true;
        }
        if !req.auth.has_valid_budget {
            push_reason(
                &mut reasons,
                SynoeReasonCode::BudgetInvalidOrMissing,
                SynoeDecisionDimension::Authorization,
                "Valid budget is required for collaborative execution.",
                "§6.4 / §10.6",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::ValidBudget,
                resource: None,
                reason: "A valid budget limit is required before collaborative execution."
                    .to_string(),
            });
            blocked = true;
        }
        if !req.auth.allow_isolated_worktree_write {
            push_reason(
                &mut reasons,
                SynoeReasonCode::IsolatedWorktreeAuthorizationMissing,
                SynoeDecisionDimension::Authorization,
                "Isolated worktree write authorization is required for CollaborativeDev writes.",
                "§10.1 / §10.7",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::IsolatedWorktreeWrite,
                resource: None,
                reason: "Isolated worktree write authorization is missing.".to_string(),
            });
            blocked = true;
        }

        let (action_mode, write_permitted, egress_permitted) = if blocked {
            (SynoePathActionMode::BlockedPendingAction, false, false)
        } else if target_uncertain {
            (
                SynoePathActionMode::ReadOnlyLocateAndPreview,
                false,
                req.auth.data_egress_allowed,
            )
        } else {
            push_reason(
                &mut reasons,
                SynoeReasonCode::CollaborativeIsolatedExecution,
                SynoeDecisionDimension::Scope,
                "CollaborativeDev isolated worktree execution permitted.",
                "§10.1 / §10.6",
            );
            (
                SynoePathActionMode::IsolatedCollaborativeExecution,
                true,
                req.auth.data_egress_allowed,
            )
        };

        let component_plan = build_component_plan(
            SynoeExecutionPath::CollaborativeDev,
            action_mode,
            &req.intent,
            &req.constraints,
            &req.auth,
        );
        return build_path_decision(
            req,
            SynoeExecutionPath::CollaborativeDev,
            upgraded_from,
            action_mode,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            write_permitted,
            egress_permitted,
            component_plan,
        );
    }

    // LightDev path.
    if unauthorized_path_found {
        let component_plan = build_component_plan(
            SynoeExecutionPath::LightDev,
            SynoePathActionMode::BlockedPendingAction,
            &req.intent,
            &req.constraints,
            &req.auth,
        );
        return build_path_decision(
            req,
            SynoeExecutionPath::LightDev,
            None,
            SynoePathActionMode::BlockedPendingAction,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            false,
            false,
            component_plan,
        );
    }

    if !req.auth.has_valid_budget {
        push_reason(
            &mut reasons,
            SynoeReasonCode::BudgetInvalidOrMissing,
            SynoeDecisionDimension::Authorization,
            "Valid budget is required before LightDev model generation.",
            "§6.4 / §10.6",
        );
        missing_authorizations.push(SynoeMissingAuthorization {
            requirement: SynoeAuthorizationRequirement::ValidBudget,
            resource: None,
            reason: "A valid budget limit is required before invoking the model.".to_string(),
        });
        let component_plan = build_component_plan(
            SynoeExecutionPath::LightDev,
            SynoePathActionMode::BlockedPendingAction,
            &req.intent,
            &req.constraints,
            &req.auth,
        );
        return build_path_decision(
            req,
            SynoeExecutionPath::LightDev,
            None,
            SynoePathActionMode::BlockedPendingAction,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            false,
            false,
            component_plan,
        );
    }

    if target_uncertain {
        let component_plan = build_component_plan(
            SynoeExecutionPath::LightDev,
            SynoePathActionMode::ReadOnlyLocateAndPreview,
            &req.intent,
            &req.constraints,
            &req.auth,
        );
        return build_path_decision(
            req,
            SynoeExecutionPath::LightDev,
            None,
            SynoePathActionMode::ReadOnlyLocateAndPreview,
            reasons,
            missing_authorizations,
            escalation_triggers,
            shared_interface_changes,
            false,
            req.auth.data_egress_allowed,
            component_plan,
        );
    }

    // Direct edit guards for LightDev (§10.7).
    let mut preview_only = false;
    if !req.constraints.host_allows_writes {
        push_reason(
            &mut reasons,
            SynoeReasonCode::HostDisallowsWrites,
            SynoeDecisionDimension::HardConstraint,
            "Host disallows writes; returning PatchPreviewOnly.",
            "§10.6 / §10.7",
        );
        preview_only = true;
    }
    if !req.constraints.project_allows_light_direct_edit {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ProjectDisallowsLightDirectEdit,
            SynoeDecisionDimension::HardConstraint,
            "Project policy disallows direct workspace edits; returning PatchPreviewOnly.",
            "§10.6 / §10.7",
        );
        preview_only = true;
    }
    if !req.auth.allow_direct_workspace_edit {
        push_reason(
            &mut reasons,
            SynoeReasonCode::DirectEditAuthorizationMissing,
            SynoeDecisionDimension::Authorization,
            "Direct workspace edit authorization is missing; returning PatchPreviewOnly.",
            "§10.7",
        );
        missing_authorizations.push(SynoeMissingAuthorization {
            requirement: SynoeAuthorizationRequirement::DirectWorkspaceEdit,
            resource: None,
            reason: "Direct workspace edit authorization is required to write in place."
                .to_string(),
        });
        preview_only = true;
    }
    if req.concurrency.workspace_has_unprotected_user_edits {
        push_reason(
            &mut reasons,
            SynoeReasonCode::UnprotectedUserEditsPresent,
            SynoeDecisionDimension::Concurrency,
            "Workspace has unprotected user edits; falling back to PatchPreviewOnly.",
            "§10.7",
        );
        preview_only = true;
    }
    if !req.concurrency.can_verify_write_precondition {
        push_reason(
            &mut reasons,
            SynoeReasonCode::WritePreconditionUnverifiable,
            SynoeDecisionDimension::Concurrency,
            "Cannot verify write precondition/snapshot; falling back to PatchPreviewOnly.",
            "§10.7",
        );
        preview_only = true;
    }

    let (action_mode, write_permitted) = if preview_only {
        push_reason(
            &mut reasons,
            SynoeReasonCode::LightDevPatchPreviewOnly,
            SynoeDecisionDimension::Scope,
            "LightDev scoped edit limited to PatchPreviewOnly.",
            "§10.7",
        );
        (SynoePathActionMode::PatchPreviewOnly, false)
    } else {
        push_reason(
            &mut reasons,
            SynoeReasonCode::LightDevControlledDirectEdit,
            SynoeDecisionDimension::Scope,
            "LightDev scoped edit approved for ControlledDirectEdit.",
            "§10.1 / §10.7",
        );
        (SynoePathActionMode::ControlledDirectEdit, true)
    };

    let component_plan = build_component_plan(
        SynoeExecutionPath::LightDev,
        action_mode,
        &req.intent,
        &req.constraints,
        &req.auth,
    );
    build_path_decision(
        req,
        SynoeExecutionPath::LightDev,
        None,
        action_mode,
        reasons,
        missing_authorizations,
        escalation_triggers,
        shared_interface_changes,
        write_permitted,
        req.auth.data_egress_allowed,
        component_plan,
    )
}

/// Evaluates whether an in-flight candidate must stop before write and escalate path rank,
/// strictly preserving task identity, budget ledger, retry count, policy version, destination
/// allow-list, completed operation IDs, and candidate digest (§10.6, L02).
pub fn evaluate_synoe_midflight_escalation(
    ledger: &SynoeTaskContinuityLedger,
    obs: &SynoeMidFlightObservation,
) -> SynoeEscalationDecision {
    let mut reasons = Vec::new();
    let mut missing_authorizations = Vec::new();
    let mut triggers = Vec::new();
    let shared_interface_changes = obs.shared_interface_changes.clone();
    let mut to_path = ledger.current_path;
    let mut escalate_to_collaborative = false;
    let mut escalate_to_autonomous = false;

    if obs.constraints.stop_requested {
        push_reason(
            &mut reasons,
            SynoeReasonCode::StopRequested,
            SynoeDecisionDimension::HardConstraint,
            "Stop requested mid-flight; halting before write.",
            "§8.5 / §10.6",
        );
        triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::StopRequested,
            summary: "Stop requested during execution".to_string(),
            target_path: None,
            requires_stop_before_write: true,
        });
    }

    if !obs.shared_interface_changes.is_empty() {
        for change in &obs.shared_interface_changes {
            push_reason(
                &mut reasons,
                SynoeReasonCode::SharedInterfaceChanged,
                SynoeDecisionDimension::Risk,
                &format!(
                    "Mid-flight candidate touches shared interface '{}' ({}).",
                    change.interface_name, change.symbol
                ),
                "§10.6 / L02",
            );
            triggers.push(SynoeEscalationTrigger {
                kind: SynoeEscalationTriggerKind::SharedInterfaceChange,
                summary: format!(
                    "Shared interface '{}' ({}) impacted",
                    change.interface_name, change.symbol
                ),
                target_path: Some(change.file_path.clone()),
                requires_stop_before_write: true,
            });
        }
        escalate_to_collaborative = true;
    }

    if !obs.added_writers.is_empty() {
        for writer in &obs.added_writers {
            push_reason(
                &mut reasons,
                SynoeReasonCode::ActiveParallelWriterDetected,
                SynoeDecisionDimension::Concurrency,
                &format!(
                    "Parallel writer '{}' detected on '{}' in worktree '{}'.",
                    writer.writer_id, writer.path, writer.worktree_id
                ),
                "§10.6 / L02",
            );
            triggers.push(SynoeEscalationTrigger {
                kind: SynoeEscalationTriggerKind::ParallelWriterAdded,
                summary: format!(
                    "Parallel writer '{}' added on '{}'",
                    writer.writer_id, writer.path
                ),
                target_path: Some(writer.path.clone()),
                requires_stop_before_write: true,
            });
        }
        escalate_to_collaborative = true;
    }

    let mut dummy_high_priv = false;
    if record_risk_signals(
        &obs.new_risk_signals,
        &obs.current_auth,
        &mut reasons,
        &mut missing_authorizations,
        &mut triggers,
        &mut dummy_high_priv,
    ) {
        escalate_to_collaborative = true;
    }

    let unauthorized_expansion = check_unauthorized_paths(
        &obs.observed_paths,
        &obs.current_auth.authorized_paths,
        &mut reasons,
        &mut missing_authorizations,
        &mut triggers,
    );
    if unauthorized_expansion {
        escalate_to_collaborative = true;
    }

    let unique_observed = unique_normalized_paths(&obs.observed_paths);
    if ledger.current_path.rank() <= SynoeExecutionPath::LightDev.rank()
        && unique_observed.len() > SYNOE_LIGHT_DEV_MAX_FILES
    {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ScopeExceedsLightFileLimit,
            SynoeDecisionDimension::Scope,
            &format!(
                "Observed file count {} exceeds LightDev limit {}.",
                unique_observed.len(),
                SYNOE_LIGHT_DEV_MAX_FILES
            ),
            "§10.6 / L02",
        );
        triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::ScopeExceedsLightLimit,
            summary: format!(
                "Observed file count {} exceeds limit {}",
                unique_observed.len(),
                SYNOE_LIGHT_DEV_MAX_FILES
            ),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_collaborative = true;
    }

    if obs.constraints.task_spec_requires_isolation {
        push_reason(
            &mut reasons,
            SynoeReasonCode::TaskSpecRequiresIsolation,
            SynoeDecisionDimension::HardConstraint,
            "Task spec requires isolated worktree execution.",
            "§10.6",
        );
        escalate_to_collaborative = true;
    }

    if obs.constraints.require_stronger_isolation {
        push_reason(
            &mut reasons,
            SynoeReasonCode::StrongerIsolationRequested,
            SynoeDecisionDimension::HardConstraint,
            "Stronger isolation requested mid-flight.",
            "§10.6",
        );
        triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::StrongerIsolationRequested,
            summary: "Stronger isolation requested before continuing write".to_string(),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_collaborative = true;
    }

    if obs.newly_detected_unattended {
        push_reason(
            &mut reasons,
            SynoeReasonCode::UnattendedGoalSelected,
            SynoeDecisionDimension::Continuity,
            "Task transitioned to unattended execution mid-flight.",
            "§10.6 / L02",
        );
        triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::UnattendedContinuation,
            summary: "Unattended continuation detected mid-flight".to_string(),
            target_path: None,
            requires_stop_before_write: true,
        });
        escalate_to_autonomous = true;

        if obs.constraints.task_spec_forbids_autonomous {
            push_reason(
                &mut reasons,
                SynoeReasonCode::AutonomousForbiddenByTaskSpec,
                SynoeDecisionDimension::HardConstraint,
                "Task spec forbids autonomous continuation.",
                "§10.6",
            );
        }
        if !obs.current_auth.allow_autonomous_run {
            push_reason(
                &mut reasons,
                SynoeReasonCode::AutonomousAuthorizationMissing,
                SynoeDecisionDimension::Authorization,
                "Autonomous execution authorization missing for mid-flight transition.",
                "§10.6",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::AutonomousExecution,
                resource: None,
                reason:
                    "Cannot transition to unattended execution without autonomous authorization."
                        .to_string(),
            });
        }
        if !obs.current_auth.has_valid_budget {
            push_reason(
                &mut reasons,
                SynoeReasonCode::BudgetInvalidOrMissing,
                SynoeDecisionDimension::Authorization,
                "Valid budget missing for unattended continuation.",
                "§6.4 / §10.6",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::ValidBudget,
                resource: None,
                reason: "Valid budget is required for unattended continuation.".to_string(),
            });
        }
        if !obs.current_auth.has_recovery_policy {
            push_reason(
                &mut reasons,
                SynoeReasonCode::RecoveryPolicyMissing,
                SynoeDecisionDimension::Authorization,
                "Recovery policy missing for unattended continuation.",
                "§10.6 / §11.3",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::RecoveryPolicy,
                resource: None,
                reason: "Recovery policy is required for unattended continuation.".to_string(),
            });
        }
        if !obs.current_auth.has_checkpoint_lease_policy {
            push_reason(
                &mut reasons,
                SynoeReasonCode::CheckpointLeasePolicyMissing,
                SynoeDecisionDimension::Authorization,
                "Checkpoint and lease policy missing for unattended continuation.",
                "§10.1 / §11.2",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::CheckpointAndLeasePolicy,
                resource: None,
                reason: "Checkpoint and lease policy is required for unattended continuation."
                    .to_string(),
            });
        }
    }

    if escalate_to_autonomous && to_path.rank() < SynoeExecutionPath::LongRunningAutonomous.rank() {
        to_path = SynoeExecutionPath::LongRunningAutonomous;
    } else if escalate_to_collaborative
        && to_path.rank() < SynoeExecutionPath::CollaborativeDev.rank()
    {
        to_path = SynoeExecutionPath::CollaborativeDev;
    }

    let path_upgraded = to_path.rank() > ledger.current_path.rank();
    if (path_upgraded || escalate_to_collaborative || escalate_to_autonomous)
        && !obs.current_auth.allow_isolated_worktree_write
        && to_path.requires_isolated_worktree()
    {
        push_reason(
            &mut reasons,
            SynoeReasonCode::IsolatedWorktreeAuthorizationMissing,
            SynoeDecisionDimension::Authorization,
            "Isolated worktree write authorization missing for escalated path.",
            "§10.1 / §10.6",
        );
        missing_authorizations.push(SynoeMissingAuthorization {
            requirement: SynoeAuthorizationRequirement::IsolatedWorktreeWrite,
            resource: None,
            reason: "Escalated path requires isolated worktree write authorization.".to_string(),
        });
    }

    if obs.only_verification_scope_changed {
        push_reason(
            &mut reasons,
            SynoeReasonCode::VerificationScopeOnlyChanged,
            SynoeDecisionDimension::Continuity,
            "Only verification scope changed.",
            "§10.6 / L02",
        );
    }
    if obs.requires_executor_or_model_change {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ExecutorOrModelChangeRequired,
            SynoeDecisionDimension::Continuity,
            "Executor or model change requires a new Attempt.",
            "§5.3 / §10.6",
        );
    }
    if obs.requires_rework {
        push_reason(
            &mut reasons,
            SynoeReasonCode::ReworkRequired,
            SynoeDecisionDimension::Continuity,
            "Rework required; candidate cannot be reused as-is and needs a new Attempt.",
            "§5.3 / §10.6",
        );
    }

    let has_stop_trigger = triggers.iter().any(|t| t.requires_stop_before_write);
    let should_escalate = path_upgraded || has_stop_trigger;
    let stop_before_write = has_stop_trigger || path_upgraded;
    let should_escalate_to_new_executor =
        should_escalate || path_upgraded || !missing_authorizations.is_empty();

    let (can_reuse_candidate, requires_new_attempt) = if obs.only_verification_scope_changed
        && !obs.requires_executor_or_model_change
        && !obs.requires_rework
        && !should_escalate_to_new_executor
    {
        push_reason(
            &mut reasons,
            SynoeReasonCode::CandidateReused,
            SynoeDecisionDimension::Continuity,
            "Only verification scope changed; existing candidate can be reused without a new Attempt.",
            "§10.6",
        );
        (true, false)
    } else if obs.requires_executor_or_model_change
        || obs.requires_rework
        || should_escalate_to_new_executor
    {
        push_reason(
            &mut reasons,
            SynoeReasonCode::NewAttemptRequired,
            SynoeDecisionDimension::Continuity,
            "Executor/model change, rework, or boundary escalation requires a new Attempt.",
            "§5.3 / §10.6",
        );
        (false, true)
    } else {
        (false, false)
    };

    if should_escalate {
        push_reason(
            &mut reasons,
            SynoeReasonCode::MidFlightEscalationTriggered,
            SynoeDecisionDimension::Continuity,
            "Mid-flight escalation triggered; stop before write and preserve continuity ledger.",
            "§10.6 / L02",
        );
    } else {
        push_reason(
            &mut reasons,
            SynoeReasonCode::MidFlightNoEscalation,
            SynoeDecisionDimension::Continuity,
            "No mid-flight path escalation required.",
            "§10.6 / L02",
        );
    }

    let hit_reason_codes = reasons.iter().map(|r| r.code).collect();
    let components = SynoeComponentActivationPlan {
        planner: SynoeComponentActivation {
            enabled: to_path.requires_axon_orchestration() && !obs.constraints.stop_requested,
            reason: if obs.constraints.stop_requested {
                "disabled due to stop request".to_string()
            } else if to_path.requires_axon_orchestration() {
                format!("enabled for {} orchestration", to_path.as_str())
            } else {
                "skipped; local deterministic routing handles current path".to_string()
            },
        },
        memory_recall: SynoeComponentActivation {
            enabled: false,
            reason: "not expanded during mid-flight escalation check".to_string(),
        },
        tools: SynoeComponentActivation {
            enabled: !stop_before_write,
            reason: if stop_before_write {
                "write tools stopped before write pending escalation resolution".to_string()
            } else {
                "existing scoped tools permitted".to_string()
            },
        },
        isolation: SynoeComponentActivation {
            enabled: to_path.requires_isolated_worktree(),
            reason: if to_path.requires_isolated_worktree() {
                "isolated worktree required for escalated path".to_string()
            } else {
                "not required on current path".to_string()
            },
        },
        verification: SynoeComponentActivation {
            enabled: obs.only_verification_scope_changed
                || obs.constraints.require_full_verification
                || to_path.requires_axon_orchestration(),
            reason: if obs.constraints.require_full_verification {
                "full verification required by hard constraint".to_string()
            } else if obs.only_verification_scope_changed {
                "verification scope updated while reusing candidate".to_string()
            } else if to_path.requires_axon_orchestration() {
                "independent verification required for escalated path".to_string()
            } else {
                "directed verification sufficient".to_string()
            },
        },
    };

    let telemetry_record = SynoeRoutingTelemetryRecord {
        task_id: ledger.task_id.clone(),
        attempt_id: ledger.attempt_id.clone(),
        path: to_path,
        upgraded_from: if path_upgraded {
            Some(ledger.current_path)
        } else {
            None
        },
        rule_version: SYNOE_PATH_RULE_VERSION.to_string(),
        policy_version: ledger.policy_version.clone(),
        hit_reason_codes,
        extra_planner_model_calls: 0,
        components,
    };

    SynoeEscalationDecision {
        should_escalate,
        stop_before_write,
        from_path: ledger.current_path,
        to_path,
        rule_version: SYNOE_PATH_RULE_VERSION.to_string(),
        triggers,
        reasons,
        missing_authorizations,
        shared_interface_changes,
        preserved_task_id: ledger.task_id.clone(),
        preserved_attempt_id: ledger.attempt_id.clone(),
        preserved_spent_tokens: ledger.spent_tokens,
        preserved_spent_model_calls: ledger.spent_model_calls,
        preserved_auto_retry_count: ledger.auto_retry_count,
        preserved_policy_version: ledger.policy_version.clone(),
        preserved_allowed_destinations: ledger.allowed_destinations.clone(),
        preserved_completed_op_ids: ledger.completed_op_ids.clone(),
        preserved_candidate_digest: ledger.candidate_digest.clone(),
        can_reuse_candidate,
        requires_new_attempt,
        extra_planner_model_calls: 0,
        telemetry_record,
    }
}

fn push_reason(
    reasons: &mut Vec<SynoeDecisionReason>,
    code: SynoeReasonCode,
    dimension: SynoeDecisionDimension,
    summary: &str,
    clause: &str,
) {
    reasons.push(SynoeDecisionReason {
        code,
        dimension,
        summary: summary.to_string(),
        clause: clause.to_string(),
    });
}

fn record_shared_interfaces(
    scope: &SynoeChangeScope,
    reasons: &mut Vec<SynoeDecisionReason>,
    triggers: &mut Vec<SynoeEscalationTrigger>,
) -> bool {
    let mut touched = false;
    if !scope.shared_interface_changes.is_empty() {
        touched = true;
        for change in &scope.shared_interface_changes {
            push_reason(
                reasons,
                SynoeReasonCode::SharedInterfaceChanged,
                SynoeDecisionDimension::Risk,
                &format!(
                    "Shared interface '{}' ({}) touched at '{}'.",
                    change.interface_name, change.symbol, change.file_path
                ),
                "§10.6 / L02",
            );
            triggers.push(SynoeEscalationTrigger {
                kind: SynoeEscalationTriggerKind::SharedInterfaceChange,
                summary: format!(
                    "Shared interface '{}' ({}) changed",
                    change.interface_name, change.symbol
                ),
                target_path: Some(change.file_path.clone()),
                requires_stop_before_write: true,
            });
        }
    } else if scope.touches_shared_interface {
        touched = true;
        push_reason(
            reasons,
            SynoeReasonCode::SharedInterfaceChanged,
            SynoeDecisionDimension::Risk,
            "Change scope marks touches_shared_interface=true.",
            "§10.6 / L02",
        );
        triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::SharedInterfaceChange,
            summary: "Shared interface touched without detailed itemization".to_string(),
            target_path: None,
            requires_stop_before_write: true,
        });
    }
    touched
}

fn record_risk_signals(
    risk: &SynoeRiskSignals,
    auth: &SynoeAuthorizationSnapshot,
    reasons: &mut Vec<SynoeDecisionReason>,
    missing_authorizations: &mut Vec<SynoeMissingAuthorization>,
    triggers: &mut Vec<SynoeEscalationTrigger>,
    high_privilege_blocked: &mut bool,
) -> bool {
    let flags: [(bool, &str); 8] = [
        (risk.touches_permissions, "permissions"),
        (risk.touches_credentials, "credentials"),
        (
            risk.touches_dependencies_or_lockfile,
            "dependencies/lockfile",
        ),
        (risk.touches_build_config, "build config"),
        (risk.touches_db_migration, "db migration"),
        (risk.touches_shared_protocol, "shared protocol"),
        (risk.touches_baseline_tests_or_ci, "baseline tests/CI"),
        (
            risk.touches_shared_entry_or_manifest,
            "shared entry/manifest",
        ),
    ];

    let mut any = false;
    for (active, label) in flags {
        if active {
            any = true;
            push_reason(
                reasons,
                SynoeReasonCode::RiskBoundaryTouched,
                SynoeDecisionDimension::Risk,
                &format!("Risk boundary touched: {label}."),
                "§10.6 / §12.1",
            );
            triggers.push(SynoeEscalationTrigger {
                kind: SynoeEscalationTriggerKind::RiskBoundaryTouched,
                summary: format!("Risk boundary touched: {label}"),
                target_path: None,
                requires_stop_before_write: true,
            });
        }
    }

    if risk.has_high_privilege_risk() && !auth.allow_protected_risk_changes {
        *high_privilege_blocked = true;
        push_reason(
            reasons,
            SynoeReasonCode::ProtectedRiskChangeUnauthorized,
            SynoeDecisionDimension::Authorization,
            "Protected high-privilege risk change is not authorized.",
            "§9.1 / §10.6 / §12.1",
        );
        missing_authorizations.push(SynoeMissingAuthorization {
            requirement: SynoeAuthorizationRequirement::ProtectedRiskChange,
            resource: None,
            reason: "Explicit allow_protected_risk_changes authorization is required.".to_string(),
        });
    }

    any
}

fn record_active_writers(
    writers: &[SynoeActiveWriter],
    reasons: &mut Vec<SynoeDecisionReason>,
    triggers: &mut Vec<SynoeEscalationTrigger>,
) -> bool {
    if writers.is_empty() {
        return false;
    }
    for writer in writers {
        push_reason(
            reasons,
            SynoeReasonCode::ActiveParallelWriterDetected,
            SynoeDecisionDimension::Concurrency,
            &format!(
                "Active writer '{}' holds '{}' in worktree '{}'.",
                writer.writer_id, writer.path, writer.worktree_id
            ),
            "§10.6 / §10.7",
        );
        triggers.push(SynoeEscalationTrigger {
            kind: SynoeEscalationTriggerKind::ParallelWriterAdded,
            summary: format!("Active writer '{}' on '{}'", writer.writer_id, writer.path),
            target_path: Some(writer.path.clone()),
            requires_stop_before_write: true,
        });
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedPath {
    root: Option<String>,
    segments: Vec<String>,
}

fn normalize_path(raw: &str) -> Option<NormalizedPath> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (root, rest) = if let Some(stripped) = trimmed.strip_prefix('/') {
        (Some("/".to_string()), stripped)
    } else {
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            let after_drive = &trimmed[2..];
            let rest = after_drive.strip_prefix('/').unwrap_or(after_drive);
            (Some(format!("{drive}:")), rest)
        } else {
            (None, trimmed)
        }
    };

    let mut segments = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        segments.push(seg.to_string());
    }

    Some(NormalizedPath { root, segments })
}

fn normalized_key(raw: &str) -> String {
    match normalize_path(raw) {
        Some(np) => match np.root {
            Some(root) => {
                if np.segments.is_empty() {
                    root
                } else if root == "/" {
                    format!("/{}", np.segments.join("/"))
                } else {
                    format!("{root}/{}", np.segments.join("/"))
                }
            }
            None => np.segments.join("/"),
        },
        None => raw.replace('\\', "/"),
    }
}

fn unique_normalized_paths(paths: &[String]) -> BTreeSet<String> {
    paths.iter().map(|p| normalized_key(p)).collect()
}

fn is_path_within_authorized(target: &str, authorized_paths: &[String]) -> bool {
    let Some(target_np) = normalize_path(target) else {
        return false;
    };
    if authorized_paths.is_empty() {
        // Traversal / NUL already rejected above; scope allow-list not restricted.
        return true;
    }

    authorized_paths.iter().any(|auth| {
        let Some(auth_np) = normalize_path(auth) else {
            return false;
        };
        if auth_np.root != target_np.root {
            return false;
        }
        target_np.segments.len() >= auth_np.segments.len()
            && target_np.segments[..auth_np.segments.len()] == auth_np.segments[..]
    })
}

fn check_unauthorized_paths(
    target_paths: &[String],
    authorized_paths: &[String],
    reasons: &mut Vec<SynoeDecisionReason>,
    missing_authorizations: &mut Vec<SynoeMissingAuthorization>,
    triggers: &mut Vec<SynoeEscalationTrigger>,
) -> bool {
    let mut any_unauthorized = false;
    for path in target_paths {
        if !is_path_within_authorized(path, authorized_paths) {
            any_unauthorized = true;
            push_reason(
                reasons,
                SynoeReasonCode::PathOutOfAuthorizedScope,
                SynoeDecisionDimension::Authorization,
                &format!("Target path '{path}' is outside authorized write scope."),
                "§9.1 / §10.6",
            );
            missing_authorizations.push(SynoeMissingAuthorization {
                requirement: SynoeAuthorizationRequirement::PathWriteScope,
                resource: Some(path.clone()),
                reason: format!("Write access to '{path}' is outside authorized_paths."),
            });
            triggers.push(SynoeEscalationTrigger {
                kind: SynoeEscalationTriggerKind::UnauthorizedPathExpansion,
                summary: format!("Unauthorized path expansion: '{path}'"),
                target_path: Some(path.clone()),
                requires_stop_before_write: true,
            });
        }
    }
    any_unauthorized
}

fn disabled_component_plan(reason: &str) -> SynoeComponentActivationPlan {
    let make = || SynoeComponentActivation {
        enabled: false,
        reason: reason.to_string(),
    };
    SynoeComponentActivationPlan {
        planner: make(),
        memory_recall: make(),
        tools: make(),
        isolation: make(),
        verification: make(),
    }
}

fn build_component_plan(
    path: SynoeExecutionPath,
    action_mode: SynoePathActionMode,
    intent: &SynoePathIntent,
    constraints: &SynoeHardConstraints,
    auth: &SynoeAuthorizationSnapshot,
) -> SynoeComponentActivationPlan {
    let is_blocked = action_mode == SynoePathActionMode::BlockedPendingAction;
    let is_readonly = action_mode == SynoePathActionMode::ReadOnly;

    let planner = SynoeComponentActivation {
        enabled: !is_blocked && path.requires_axon_orchestration(),
        reason: if is_blocked {
            "disabled while blocked pending action".to_string()
        } else if path.requires_axon_orchestration() {
            format!("enabled for {} coordination", path.as_str())
        } else {
            "skipped; local deterministic routing requires zero planner model calls".to_string()
        },
    };

    let memory_recall = SynoeComponentActivation {
        enabled: !is_blocked && intent.needs_memory_recall,
        reason: if is_blocked {
            "disabled while blocked pending action".to_string()
        } else if intent.needs_memory_recall {
            "enabled on demand by user intent".to_string()
        } else {
            "skipped by default (§7.2 / §10.7)".to_string()
        },
    };

    let tools = SynoeComponentActivation {
        enabled: !is_blocked
            && (!is_readonly
                || intent.needs_readonly_tools
                || intent.requires_multi_role_investigation),
        reason: if is_blocked {
            "disabled while blocked pending action".to_string()
        } else if is_readonly && intent.needs_readonly_tools {
            "read-only tools enabled on demand".to_string()
        } else if is_readonly && intent.requires_multi_role_investigation {
            "read-only investigation tools enabled".to_string()
        } else if is_readonly {
            "skipped; pure chat/explain needs no tools".to_string()
        } else if action_mode == SynoePathActionMode::ReadOnlyLocateAndPreview {
            "read-only locate/preview tools enabled; writes disabled".to_string()
        } else if action_mode == SynoePathActionMode::PatchPreviewOnly {
            "read/diff preview tools enabled; direct writes disabled".to_string()
        } else {
            "controlled scoped tools enabled".to_string()
        },
    };

    let isolation = SynoeComponentActivation {
        enabled: !is_blocked && !is_readonly && path.requires_isolated_worktree(),
        reason: if is_blocked {
            "disabled while blocked pending action".to_string()
        } else if is_readonly {
            "skipped for read-only work".to_string()
        } else if path.requires_isolated_worktree() {
            "isolated Git worktree required for write execution".to_string()
        } else {
            "skipped; reversible LightDev scope uses controlled edit or preview".to_string()
        },
    };

    let verification = SynoeComponentActivation {
        enabled: !is_blocked
            && !is_readonly
            && (constraints.require_full_verification
                || path.requires_axon_orchestration()
                || auth.allow_directed_test
                || auth.allow_full_verification),
        reason: if is_blocked {
            "disabled while blocked pending action".to_string()
        } else if is_readonly {
            "skipped for read-only query".to_string()
        } else if constraints.require_full_verification {
            if auth.allow_full_verification {
                "full verification enabled by hard constraint".to_string()
            } else {
                "full verification requested; authorization pending".to_string()
            }
        } else if path.requires_axon_orchestration() {
            "independent verification required".to_string()
        } else if auth.allow_directed_test {
            "directed verification enabled for scoped edit (§12.5)".to_string()
        } else {
            "no verification authorization available".to_string()
        },
    };

    SynoeComponentActivationPlan {
        planner,
        memory_recall,
        tools,
        isolation,
        verification,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_path_decision(
    req: &SynoePathEvaluationRequest,
    path: SynoeExecutionPath,
    upgraded_from: Option<SynoeExecutionPath>,
    action_mode: SynoePathActionMode,
    reasons: Vec<SynoeDecisionReason>,
    missing_authorizations: Vec<SynoeMissingAuthorization>,
    escalation_triggers: Vec<SynoeEscalationTrigger>,
    shared_interface_changes: Vec<SynoeSharedInterfaceChange>,
    write_permitted: bool,
    egress_permitted: bool,
    component_plan: SynoeComponentActivationPlan,
) -> SynoePathDecision {
    let hit_reason_codes = reasons.iter().map(|r| r.code).collect();
    let telemetry_record = SynoeRoutingTelemetryRecord {
        task_id: req.task_id.clone(),
        attempt_id: req.attempt_id.clone(),
        path,
        upgraded_from,
        rule_version: SYNOE_PATH_RULE_VERSION.to_string(),
        policy_version: req.auth.policy_version.clone(),
        hit_reason_codes,
        extra_planner_model_calls: 0,
        components: component_plan.clone(),
    };

    SynoePathDecision {
        path,
        action_mode,
        rule_version: SYNOE_PATH_RULE_VERSION.to_string(),
        reasons,
        missing_authorizations,
        escalation_triggers,
        shared_interface_changes,
        write_permitted,
        egress_permitted,
        extra_planner_model_calls: 0,
        component_plan,
        telemetry_record,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_handles_windows_slashes_and_dot_segments() {
        assert_eq!(normalized_key(r".\src\ui\save.rs"), "src/ui/save.rs");
        assert_eq!(normalized_key("src//ui/./save.rs"), "src/ui/save.rs");
        assert_eq!(normalized_key(r"D:\repo\src\lib.rs"), "d:/repo/src/lib.rs");
    }

    #[test]
    fn path_scope_blocks_traversal_nul_root_mismatch_and_sibling_prefix() {
        let allowed = vec!["src".to_string(), "crates/ui".to_string()];
        assert!(is_path_within_authorized("src/button.rs", &allowed));
        assert!(is_path_within_authorized(r"src\button.rs", &allowed));
        assert!(is_path_within_authorized("crates/ui/save.rs", &allowed));

        // Sibling prefix trick must fail.
        assert!(!is_path_within_authorized("src_other/button.rs", &allowed));
        // Traversal must fail.
        assert!(!is_path_within_authorized("src/../Cargo.toml", &allowed));
        assert!(!is_path_within_authorized("../outside.rs", &allowed));
        // NUL and empty must fail.
        assert!(!is_path_within_authorized("src/a\0b.rs", &allowed));
        assert!(!is_path_within_authorized("", &allowed));
        // Absolute path against relative allow-list must fail.
        assert!(!is_path_within_authorized("/etc/passwd", &allowed));
        assert!(!is_path_within_authorized(r"C:\Windows\win.ini", &allowed));
    }

    #[test]
    fn unique_normalized_paths_deduplicates_mixed_separators() {
        let paths = vec![
            r"src\ui\save.rs".to_string(),
            "./src/ui/save.rs".to_string(),
            "src//ui/save.rs".to_string(),
        ];
        assert_eq!(unique_normalized_paths(&paths).len(), 1);
    }

    #[test]
    fn traversal_rejected_even_when_authorized_paths_empty() {
        assert!(!is_path_within_authorized("src/../secret.txt", &[]));
        assert!(is_path_within_authorized("src/save.rs", &[]));
    }
}
