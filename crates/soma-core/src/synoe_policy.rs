//! Pure policy evaluator for unified authorization, monotonic scope narrowing,
//! cross-model destination tightening, revocation isolation, and grant reuse.
//!
//! # Module Card (§20.3)
//! - **Responsibility**: Pure, deterministic evaluation of task/subtask authorization across
//!   project, workspace path, model destination domain, tool name, write permission, cost tier,
//!   and `policy_version`; monotonic child scope narrowing; U05 cross-model exfiltration guard;
//!   scoped revocation isolation; and cached grant reuse.
//! - **Single Owner**: `soma-core::synoe_policy` (in-memory state owned by the caller/bridge).
//! - **Allowed Callers**: `soma-core` runtime/worker dispatch entry, policy gates, and tests.
//! - **Failure Modes**: `PolicyError` variants for version mismatch, empty/traversal paths,
//!   cross-project access, scope widening, destination widening, tainted fragment leakage,
//!   or unknown/revoked grants. All failures fail closed.
//! - **Recovery Command**: `cargo test -p soma-core --locked --offline --test synoe_policy_due_e2e`
//! - **Tests**: `crates/soma-core/tests/synoe_policy_due_e2e.rs`

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Cost tier ordering enforced by policy checks (free/local strictly below paid).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyCostTier {
    LocalOnly = 0,
    FreePool = 1,
    PaidTier = 2,
}

impl PolicyCostTier {
    /// Returns the canonical `snake_case` label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalOnly => "local_only",
            Self::FreePool => "free_pool",
            Self::PaidTier => "paid_tier",
        }
    }
}

/// Data sensitivity classification attached to source context fragments (§9.4–9.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSensitivity {
    Public = 0,
    ProjectInternal = 1,
    Restricted = 2,
}

/// Structured authorization dimensions evaluated at every read, write, tool, and egress boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthDimensions {
    pub project_id: String,
    pub workspace_paths: Vec<String>,
    pub allowed_destinations: BTreeSet<String>,
    pub allowed_tools: BTreeSet<String>,
    pub write_permitted: bool,
    pub max_cost_tier: PolicyCostTier,
    pub policy_version: u64,
}

impl AuthDimensions {
    /// Normalizes paths and destination domains into canonical lowercase/slash forms.
    pub fn normalized(mut self) -> Result<Self, PolicyError> {
        self.project_id = require_non_empty("project_id", &self.project_id)?;
        if self.policy_version == 0 {
            return Err(PolicyError::InvalidInput(
                "policy_version must be >= 1".to_string(),
            ));
        }
        let mut norm_paths = Vec::with_capacity(self.workspace_paths.len());
        for raw in &self.workspace_paths {
            let p = normalize_workspace_path(raw)?;
            if !norm_paths.contains(&p) {
                norm_paths.push(p);
            }
        }
        self.workspace_paths = norm_paths;
        self.allowed_destinations = self
            .allowed_destinations
            .into_iter()
            .map(|d| normalize_domain(&d))
            .collect::<Result<BTreeSet<_>, _>>()?;
        self.allowed_tools = self
            .allowed_tools
            .into_iter()
            .map(|t| require_non_empty("tool_name", &t))
            .collect::<Result<BTreeSet<_>, _>>()?;
        Ok(self)
    }
}

/// Persisted grant issued to a task or subtask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyGrant {
    pub grant_id: String,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_grant_id: Option<String>,
    pub dimensions: AuthDimensions,
    pub revocation_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    pub revoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_reason: Option<String>,
}

/// Source attribution and destination constraints for a context fragment (§9.4, §9.5, U05).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextFragmentLabel {
    pub fragment_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub sensitivity: DataSensitivity,
    /// Empty means unknown origin and therefore NEVER sendable to external destinations.
    pub allowed_destinations: BTreeSet<String>,
    pub policy_version: u64,
    #[serde(default)]
    pub derived_from_task_id: Option<String>,
}

/// Task-level destination restriction state. Destinations can only tighten, never widen (§9.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDestinationState {
    pub task_id: String,
    pub project_id: String,
    pub allowed_destinations: BTreeSet<String>,
    pub permit_version: u64,
    pub has_restricted_data: bool,
    pub tainted_fragment_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_destination: Option<String>,
    pub attempt_count: u64,
}

/// Exact cache key for grant reuse decisions (§9.4).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AuthorizationCacheKey {
    pub project_id: String,
    pub workspace_path: String,
    pub destination_domain: String,
    pub tool_name: String,
    pub requires_write: bool,
    pub cost_tier: PolicyCostTier,
    pub policy_version: u64,
    pub revocation_version: u64,
    pub tool_version: String,
    pub purpose: String,
}

/// Authorization request evaluated before executing a read, write, tool call, or model send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRequest {
    pub task_id: String,
    pub project_id: String,
    pub workspace_path: String,
    pub destination_domain: String,
    pub tool_name: String,
    #[serde(default = "default_tool_version")]
    pub tool_version: String,
    #[serde(default = "default_purpose")]
    pub purpose: String,
    pub requires_write: bool,
    pub cost_tier: PolicyCostTier,
    pub policy_version: u64,
    #[serde(default)]
    pub context_fragments: Vec<ContextFragmentLabel>,
    #[serde(default)]
    pub is_external_send: bool,
}

fn default_tool_version() -> String {
    "v1".to_string()
}

fn default_purpose() -> String {
    "task_execution".to_string()
}

/// Machine-readable reason why a policy request was denied or blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDenyReason {
    PolicyVersionMismatch {
        expected: u64,
        got: u64,
    },
    TaskBlockedByRevocation {
        blocking_task_id: String,
        reason: String,
    },
    GrantMissing,
    GrantRevoked {
        reason: String,
    },
    GrantExpired {
        expired_at_ms: u64,
        now_ms: u64,
    },
    CrossProjectAccess {
        grant_project: String,
        request_project: String,
    },
    WorkspacePathOutOfScope {
        path: String,
    },
    DestinationNotAllowed {
        destination: String,
    },
    RestrictedContextBlocksExternalSend {
        destination: String,
    },
    ToolNotAllowed {
        tool_name: String,
    },
    WriteNotPermitted,
    CostTierExceeded {
        allowed: PolicyCostTier,
        requested: PolicyCostTier,
    },
    FragmentCrossProject {
        fragment_id: String,
        fragment_project: String,
    },
    FragmentUnknownOrigin {
        fragment_id: String,
    },
}

/// Outcome of evaluating a [`PolicyRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow {
        grant_id: String,
        reused_from_cache: bool,
        prompt_required: bool,
        policy_version: u64,
        revocation_version: u64,
        permit_version: u64,
    },
    Deny {
        reason: PolicyDenyReason,
    },
    Block {
        reason: PolicyDenyReason,
    },
    NeedsApproval {
        missing_summary: String,
        prompt_id: String,
    },
}

/// Outcome of revoking a task's grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationReport {
    pub revoked_task_id: String,
    pub revoked_grant_ids: Vec<String>,
    pub blocked_dependents: Vec<String>,
    pub invalidated_cache_entries: usize,
    pub new_revocation_version: u64,
}

/// Pre-approved template for constructing an independent public collaboration subtask (§9.5, U05).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndependentPublicTemplate {
    pub template_id: String,
    pub parent_task_id: String,
    pub child_task_id: String,
    pub project_id: String,
    pub allowed_destinations: BTreeSet<String>,
    pub approved_fragment_ids: BTreeSet<String>,
    pub policy_version: u64,
}

/// Verified plan for an independent public subtask guaranteed to carry zero restricted fragments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSubtaskPlan {
    pub template_id: String,
    pub child_task_id: String,
    pub project_id: String,
    pub allowed_destinations: BTreeSet<String>,
    pub approved_fragments: Vec<ContextFragmentLabel>,
    pub policy_version: u64,
}

/// Errors returned by policy configuration, narrowing, and U05 guard operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PolicyError {
    #[error("invalid policy input: {0}")]
    InvalidInput(String),

    #[error("policy version mismatch: expected {expected}, got {got}")]
    PolicyVersionMismatch { expected: u64, got: u64 },

    #[error("grant not found: {0}")]
    GrantNotFound(String),

    #[error("grant is revoked or task '{task_id}' is blocked: {reason}")]
    TaskBlocked { task_id: String, reason: String },

    #[error("scope widening denied on dimension '{dimension}': {detail}")]
    ScopeWideningDenied { dimension: String, detail: String },

    #[error(
        "destination widening denied for task '{task_id}': {destination} is outside allowed set"
    )]
    DestinationWideningDenied {
        task_id: String,
        destination: String,
    },

    #[error("cross-project access denied: expected '{expected}', got '{got}'")]
    CrossProjectDenied { expected: String, got: String },

    #[error(
        "restricted or unapproved fragment '{fragment_id}' rejected for public subtask: {reason}"
    )]
    RestrictedFragmentRejected { fragment_id: String, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedDecision {
    grant_id: String,
    expires_at_ms: Option<u64>,
    policy_version: u64,
    revocation_version: u64,
}

/// Pure in-memory policy evaluator with grant inheritance, destination tightening,
/// revocation isolation, and cached grant reuse.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyEvaluator {
    current_policy_version: u64,
    global_revocation_version: u64,
    next_prompt_seq: u64,
    prompts_issued: u64,
    grants_by_id: BTreeMap<String, PolicyGrant>,
    task_grants: BTreeMap<String, Vec<String>>,
    task_destinations: BTreeMap<String, TaskDestinationState>,
    dependents: BTreeMap<String, BTreeSet<String>>,
    blocked_tasks: BTreeMap<String, (String, String)>, // task_id -> (blocking_root_task_id, reason)
    cache: BTreeMap<(String, AuthorizationCacheKey), CachedDecision>,
    global_tainted_fragments: BTreeSet<String>,
}

impl PolicyEvaluator {
    /// Creates a new evaluator pinned to `policy_version` (`>= 1`).
    pub fn new(policy_version: u64) -> Result<Self, PolicyError> {
        if policy_version == 0 {
            return Err(PolicyError::InvalidInput(
                "policy_version must be >= 1".to_string(),
            ));
        }
        Ok(Self {
            current_policy_version: policy_version,
            global_revocation_version: 0,
            next_prompt_seq: 0,
            prompts_issued: 0,
            grants_by_id: BTreeMap::new(),
            task_grants: BTreeMap::new(),
            task_destinations: BTreeMap::new(),
            dependents: BTreeMap::new(),
            blocked_tasks: BTreeMap::new(),
            cache: BTreeMap::new(),
            global_tainted_fragments: BTreeSet::new(),
        })
    }

    /// Returns the active `policy_version`.
    #[must_use]
    pub const fn current_policy_version(&self) -> u64 {
        self.current_policy_version
    }

    /// Returns the total number of approval prompts emitted so far.
    #[must_use]
    pub const fn prompts_issued(&self) -> u64 {
        self.prompts_issued
    }

    /// Registers a dependency edge (`dependent_task_id` depends on `upstream_task_id`).
    pub fn register_dependency(
        &mut self,
        upstream_task_id: &str,
        dependent_task_id: &str,
    ) -> Result<(), PolicyError> {
        let up = require_non_empty("upstream_task_id", upstream_task_id)?;
        let dep = require_non_empty("dependent_task_id", dependent_task_id)?;
        if up == dep {
            return Err(PolicyError::InvalidInput(
                "task cannot depend on itself".to_string(),
            ));
        }
        self.dependents
            .entry(up.clone())
            .or_default()
            .insert(dep.clone());
        if let Some((root, reason)) = self.blocked_tasks.get(&up).cloned() {
            self.blocked_tasks.insert(dep, (root, reason));
        }
        Ok(())
    }

    /// Installs a root authorization grant for `task_id` and seeds its destination restriction state.
    pub fn install_grant(
        &mut self,
        grant_id: impl Into<String>,
        task_id: impl Into<String>,
        dimensions: AuthDimensions,
        expires_at_ms: Option<u64>,
    ) -> Result<PolicyGrant, PolicyError> {
        let grant_id = require_non_empty("grant_id", &grant_id.into())?;
        let task_id = require_non_empty("task_id", &task_id.into())?;
        let dimensions = dimensions.normalized()?;
        if dimensions.policy_version != self.current_policy_version {
            return Err(PolicyError::PolicyVersionMismatch {
                expected: self.current_policy_version,
                got: dimensions.policy_version,
            });
        }
        let grant = PolicyGrant {
            grant_id: grant_id.clone(),
            task_id: task_id.clone(),
            parent_grant_id: None,
            dimensions: dimensions.clone(),
            revocation_version: self.global_revocation_version,
            expires_at_ms,
            revoked: false,
            revoke_reason: None,
        };
        self.grants_by_id.insert(grant_id.clone(), grant.clone());
        self.task_grants
            .entry(task_id.clone())
            .or_default()
            .push(grant_id);
        self.task_destinations
            .entry(task_id.clone())
            .and_modify(|state| {
                // Installing a grant never widens an already tightened destination set.
                state.allowed_destinations = state
                    .allowed_destinations
                    .intersection(&dimensions.allowed_destinations)
                    .cloned()
                    .collect();
                state.permit_version = state.permit_version.saturating_add(1);
            })
            .or_insert_with(|| TaskDestinationState {
                task_id,
                project_id: dimensions.project_id,
                allowed_destinations: dimensions.allowed_destinations,
                permit_version: 1,
                has_restricted_data: false,
                tainted_fragment_ids: BTreeSet::new(),
                active_model_id: None,
                active_destination: None,
                attempt_count: 1,
            });
        Ok(grant)
    }

    /// Derives a monotonically narrowed child grant from `parent_grant_id` (§9.2, §9.4).
    /// Any attempt to widen project, workspace paths, destinations, tools, write access,
    /// cost tier, expiry, or policy version fails with [`PolicyError::ScopeWideningDenied`].
    pub fn derive_child_grant(
        &mut self,
        parent_grant_id: &str,
        child_grant_id: impl Into<String>,
        child_task_id: impl Into<String>,
        requested: AuthDimensions,
        expires_at_ms: Option<u64>,
    ) -> Result<PolicyGrant, PolicyError> {
        let child_grant_id = require_non_empty("child_grant_id", &child_grant_id.into())?;
        let child_task_id = require_non_empty("child_task_id", &child_task_id.into())?;
        let requested = requested.normalized()?;

        let parent = self
            .grants_by_id
            .get(parent_grant_id)
            .cloned()
            .ok_or_else(|| PolicyError::GrantNotFound(parent_grant_id.to_string()))?;

        if parent.revoked {
            return Err(PolicyError::TaskBlocked {
                task_id: parent.task_id,
                reason: parent
                    .revoke_reason
                    .unwrap_or_else(|| "parent grant revoked".to_string()),
            });
        }
        if let Some((_, reason)) = self.blocked_tasks.get(&parent.task_id) {
            return Err(PolicyError::TaskBlocked {
                task_id: parent.task_id,
                reason: reason.clone(),
            });
        }
        if requested.policy_version != parent.dimensions.policy_version {
            return Err(PolicyError::PolicyVersionMismatch {
                expected: parent.dimensions.policy_version,
                got: requested.policy_version,
            });
        }
        if requested.project_id != parent.dimensions.project_id {
            return Err(PolicyError::CrossProjectDenied {
                expected: parent.dimensions.project_id,
                got: requested.project_id,
            });
        }
        if requested.write_permitted && !parent.dimensions.write_permitted {
            return Err(PolicyError::ScopeWideningDenied {
                dimension: "write_permitted".to_string(),
                detail: "child cannot gain write permission absent from parent".to_string(),
            });
        }
        if requested.max_cost_tier > parent.dimensions.max_cost_tier {
            return Err(PolicyError::ScopeWideningDenied {
                dimension: "max_cost_tier".to_string(),
                detail: format!(
                    "child cost tier '{}' exceeds parent '{}'",
                    requested.max_cost_tier.as_str(),
                    parent.dimensions.max_cost_tier.as_str()
                ),
            });
        }
        if !requested
            .allowed_tools
            .is_subset(&parent.dimensions.allowed_tools)
        {
            let extra: Vec<_> = requested
                .allowed_tools
                .difference(&parent.dimensions.allowed_tools)
                .cloned()
                .collect();
            return Err(PolicyError::ScopeWideningDenied {
                dimension: "allowed_tools".to_string(),
                detail: format!("child requested tools absent from parent: {extra:?}"),
            });
        }

        // Effective parent destination ceiling honors prior runtime destination tightening.
        let parent_effective_dests = self
            .task_destinations
            .get(&parent.task_id)
            .map(|s| {
                parent
                    .dimensions
                    .allowed_destinations
                    .intersection(&s.allowed_destinations)
                    .cloned()
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_else(|| parent.dimensions.allowed_destinations.clone());

        if !requested
            .allowed_destinations
            .is_subset(&parent_effective_dests)
        {
            let extra: Vec<_> = requested
                .allowed_destinations
                .difference(&parent_effective_dests)
                .cloned()
                .collect();
            return Err(PolicyError::ScopeWideningDenied {
                dimension: "allowed_destinations".to_string(),
                detail: format!(
                    "child requested destinations outside parent effective set: {extra:?}"
                ),
            });
        }

        for path in &requested.workspace_paths {
            let covered = parent
                .dimensions
                .workspace_paths
                .iter()
                .any(|p| path_is_within(path, p));
            if !covered {
                return Err(PolicyError::ScopeWideningDenied {
                    dimension: "workspace_paths".to_string(),
                    detail: format!("path '{path}' escapes parent workspace scope"),
                });
            }
        }
        if requested.workspace_paths.is_empty() && !parent.dimensions.workspace_paths.is_empty() {
            return Err(PolicyError::ScopeWideningDenied {
                dimension: "workspace_paths".to_string(),
                detail: "child must specify explicit workspace_paths subset".to_string(),
            });
        }

        let effective_expiry = match (parent.expires_at_ms, expires_at_ms) {
            (Some(p), Some(c)) if c > p => {
                return Err(PolicyError::ScopeWideningDenied {
                    dimension: "expires_at_ms".to_string(),
                    detail: format!("child expiry {c} exceeds parent expiry {p}"),
                });
            }
            (Some(p), None) => Some(p),
            (_, c) => c,
        };

        let child = PolicyGrant {
            grant_id: child_grant_id.clone(),
            task_id: child_task_id.clone(),
            parent_grant_id: Some(parent.grant_id),
            dimensions: requested.clone(),
            revocation_version: parent.revocation_version,
            expires_at_ms: effective_expiry,
            revoked: false,
            revoke_reason: None,
        };
        self.grants_by_id
            .insert(child_grant_id.clone(), child.clone());
        self.task_grants
            .entry(child_task_id.clone())
            .or_default()
            .push(child_grant_id);
        self.dependents
            .entry(parent.task_id.clone())
            .or_default()
            .insert(child_task_id.clone());

        let parent_tainted = self
            .task_destinations
            .get(&parent.task_id)
            .map(|s| (s.has_restricted_data, s.tainted_fragment_ids.clone()))
            .unwrap_or_default();
        self.task_destinations.insert(
            child_task_id.clone(),
            TaskDestinationState {
                task_id: child_task_id,
                project_id: requested.project_id,
                allowed_destinations: requested.allowed_destinations,
                permit_version: 1,
                has_restricted_data: parent_tainted.0,
                tainted_fragment_ids: parent_tainted.1,
                active_model_id: None,
                active_destination: None,
                attempt_count: 1,
            },
        );
        Ok(child)
    }

    /// Tightens a task's allowed destinations before handing `fragment` to the executor (§9.5).
    /// Increments `permit_version` strictly monotonically and marks restricted fragments tainted.
    pub fn record_context_read(
        &mut self,
        task_id: &str,
        fragment: &ContextFragmentLabel,
    ) -> Result<TaskDestinationState, PolicyError> {
        let task_id = require_non_empty("task_id", task_id)?;
        let frag_project = require_non_empty("fragment.project_id", &fragment.project_id)?;
        if fragment.policy_version != self.current_policy_version {
            return Err(PolicyError::PolicyVersionMismatch {
                expected: self.current_policy_version,
                got: fragment.policy_version,
            });
        }
        if let Some((root, reason)) = self.blocked_tasks.get(&task_id) {
            return Err(PolicyError::TaskBlocked {
                task_id: root.clone(),
                reason: reason.clone(),
            });
        }
        let state = self.task_destinations.get_mut(&task_id).ok_or_else(|| {
            PolicyError::GrantNotFound(format!("no destination state initialized for '{task_id}'"))
        })?;
        if frag_project != state.project_id {
            return Err(PolicyError::CrossProjectDenied {
                expected: state.project_id.clone(),
                got: frag_project,
            });
        }
        let norm_frag_dests = fragment
            .allowed_destinations
            .iter()
            .map(|d| normalize_domain(d))
            .collect::<Result<BTreeSet<_>, _>>()?;

        // Unknown origin (empty set) collapses allowed external destinations to empty.
        state.allowed_destinations = state
            .allowed_destinations
            .intersection(&norm_frag_dests)
            .cloned()
            .collect();
        state.permit_version = state.permit_version.saturating_add(1);
        if fragment.sensitivity == DataSensitivity::Restricted || norm_frag_dests.is_empty() {
            state.has_restricted_data = true;
            state
                .tainted_fragment_ids
                .insert(fragment.fragment_id.clone());
            self.global_tainted_fragments
                .insert(fragment.fragment_id.clone());
        }
        Ok(state.clone())
    }

    /// Validates switching a task's active model/destination without widening allowed destinations.
    pub fn switch_model(
        &mut self,
        task_id: &str,
        model_id: impl Into<String>,
        destination_domain: &str,
    ) -> Result<TaskDestinationState, PolicyError> {
        let task_id = require_non_empty("task_id", task_id)?;
        let model_id = require_non_empty("model_id", &model_id.into())?;
        let dest = normalize_domain(destination_domain)?;
        let state = self.task_destinations.get_mut(&task_id).ok_or_else(|| {
            PolicyError::GrantNotFound(format!("no destination state initialized for '{task_id}'"))
        })?;
        if !state.allowed_destinations.contains(&dest) {
            return Err(PolicyError::DestinationWideningDenied {
                task_id,
                destination: dest,
            });
        }
        state.active_model_id = Some(model_id);
        state.active_destination = Some(dest);
        Ok(state.clone())
    }

    /// Starts a new attempt for `task_id` while preserving all destination restrictions (§9.5).
    pub fn start_new_attempt(
        &mut self,
        task_id: &str,
    ) -> Result<TaskDestinationState, PolicyError> {
        let task_id = require_non_empty("task_id", task_id)?;
        let state = self.task_destinations.get_mut(&task_id).ok_or_else(|| {
            PolicyError::GrantNotFound(format!("no destination state initialized for '{task_id}'"))
        })?;
        state.attempt_count = state.attempt_count.saturating_add(1);
        Ok(state.clone())
    }

    /// Derives a label for outputs/diagnostics/patches produced by `source_task_id`, inheriting
    /// its tightened destination restrictions and restricted sensitivity (§9.5).
    pub fn inherit_output_label(
        &self,
        source_task_id: &str,
        fragment_id: impl Into<String>,
    ) -> Result<ContextFragmentLabel, PolicyError> {
        let state = self.task_destinations.get(source_task_id).ok_or_else(|| {
            PolicyError::GrantNotFound(format!(
                "no destination state initialized for '{source_task_id}'"
            ))
        })?;
        Ok(ContextFragmentLabel {
            fragment_id: require_non_empty("fragment_id", &fragment_id.into())?,
            project_id: state.project_id.clone(),
            source_path: None,
            sensitivity: if state.has_restricted_data {
                DataSensitivity::Restricted
            } else {
                DataSensitivity::ProjectInternal
            },
            allowed_destinations: state.allowed_destinations.clone(),
            policy_version: self.current_policy_version,
            derived_from_task_id: Some(source_task_id.to_string()),
        })
    }

    /// Constructs an independent public subtask from a pre-approved template and fragment list.
    /// Rejects any restricted, non-public, unknown-origin, cross-project, or tainted fragment (U05).
    pub fn build_public_independent_subtask(
        &self,
        template: &IndependentPublicTemplate,
        candidate_fragments: &[ContextFragmentLabel],
    ) -> Result<PublicSubtaskPlan, PolicyError> {
        if template.policy_version != self.current_policy_version {
            return Err(PolicyError::PolicyVersionMismatch {
                expected: self.current_policy_version,
                got: template.policy_version,
            });
        }
        let tmpl_dests = template
            .allowed_destinations
            .iter()
            .map(|d| normalize_domain(d))
            .collect::<Result<BTreeSet<_>, _>>()?;
        if tmpl_dests.is_empty() {
            return Err(PolicyError::InvalidInput(
                "independent public template requires non-empty allowed_destinations".to_string(),
            ));
        }

        let mut approved = Vec::with_capacity(candidate_fragments.len());
        for frag in candidate_fragments {
            if frag.project_id != template.project_id {
                return Err(PolicyError::RestrictedFragmentRejected {
                    fragment_id: frag.fragment_id.clone(),
                    reason: format!(
                        "cross-project fragment '{}' != template project '{}'",
                        frag.project_id, template.project_id
                    ),
                });
            }
            if frag.sensitivity != DataSensitivity::Public {
                return Err(PolicyError::RestrictedFragmentRejected {
                    fragment_id: frag.fragment_id.clone(),
                    reason: format!("fragment sensitivity {:?} is not Public", frag.sensitivity),
                });
            }
            if self.global_tainted_fragments.contains(&frag.fragment_id) {
                return Err(PolicyError::RestrictedFragmentRejected {
                    fragment_id: frag.fragment_id.clone(),
                    reason: "fragment originated from a restricted read".to_string(),
                });
            }
            if let Some(ref src_task) = frag.derived_from_task_id
                && self
                    .task_destinations
                    .get(src_task)
                    .is_some_and(|s| s.has_restricted_data)
            {
                return Err(PolicyError::RestrictedFragmentRejected {
                    fragment_id: frag.fragment_id.clone(),
                    reason: format!("fragment derived from restricted task '{src_task}'"),
                });
            }
            if !template.approved_fragment_ids.contains(&frag.fragment_id) {
                return Err(PolicyError::RestrictedFragmentRejected {
                    fragment_id: frag.fragment_id.clone(),
                    reason: "fragment not in pre-approved template manifest".to_string(),
                });
            }
            let frag_dests = frag
                .allowed_destinations
                .iter()
                .map(|d| normalize_domain(d))
                .collect::<Result<BTreeSet<_>, _>>()?;
            if frag_dests.is_empty() || !tmpl_dests.is_subset(&frag_dests) {
                return Err(PolicyError::RestrictedFragmentRejected {
                    fragment_id: frag.fragment_id.clone(),
                    reason: "fragment destinations do not permit template destinations".to_string(),
                });
            }
            approved.push(frag.clone());
        }

        Ok(PublicSubtaskPlan {
            template_id: template.template_id.clone(),
            child_task_id: template.child_task_id.clone(),
            project_id: template.project_id.clone(),
            allowed_destinations: tmpl_dests,
            approved_fragments: approved,
            policy_version: template.policy_version,
        })
    }

    /// Evaluates an authorization request with full dimension checks, destination tightening,
    /// revocation isolation, and cached grant reuse.
    pub fn evaluate(&mut self, req: &PolicyRequest, now_ms: u64) -> PolicyDecision {
        // 1. Policy version check.
        if req.policy_version != self.current_policy_version {
            return PolicyDecision::Deny {
                reason: PolicyDenyReason::PolicyVersionMismatch {
                    expected: self.current_policy_version,
                    got: req.policy_version,
                },
            };
        }

        // 2. Normalize request path and destination domain fail-closed.
        let norm_path = match normalize_workspace_path(&req.workspace_path) {
            Ok(p) => p,
            Err(_) => {
                return PolicyDecision::Deny {
                    reason: PolicyDenyReason::WorkspacePathOutOfScope {
                        path: req.workspace_path.clone(),
                    },
                };
            }
        };
        let norm_dest = match normalize_domain(&req.destination_domain) {
            Ok(d) => d,
            Err(_) => {
                return PolicyDecision::Deny {
                    reason: PolicyDenyReason::DestinationNotAllowed {
                        destination: req.destination_domain.clone(),
                    },
                };
            }
        };

        // 3. Revocation isolation check: blocks ONLY affected task + transitive dependents.
        if let Some((blocking_task_id, reason)) = self.blocked_tasks.get(&req.task_id) {
            return PolicyDecision::Block {
                reason: PolicyDenyReason::TaskBlockedByRevocation {
                    blocking_task_id: blocking_task_id.clone(),
                    reason: reason.clone(),
                },
            };
        }

        // 4. Fragment checks (cross-project, unknown origin, destination intersection).
        let mut fragment_dest_intersection: Option<BTreeSet<String>> = None;
        for frag in &req.context_fragments {
            if frag.project_id != req.project_id {
                return PolicyDecision::Deny {
                    reason: PolicyDenyReason::FragmentCrossProject {
                        fragment_id: frag.fragment_id.clone(),
                        fragment_project: frag.project_id.clone(),
                    },
                };
            }
            let frag_dests: Result<BTreeSet<String>, _> = frag
                .allowed_destinations
                .iter()
                .map(|d| normalize_domain(d))
                .collect();
            let Ok(frag_dests) = frag_dests else {
                return PolicyDecision::Deny {
                    reason: PolicyDenyReason::FragmentUnknownOrigin {
                        fragment_id: frag.fragment_id.clone(),
                    },
                };
            };
            if frag_dests.is_empty() && req.is_external_send {
                return PolicyDecision::Deny {
                    reason: PolicyDenyReason::FragmentUnknownOrigin {
                        fragment_id: frag.fragment_id.clone(),
                    },
                };
            }
            fragment_dest_intersection = Some(match fragment_dest_intersection {
                None => frag_dests,
                Some(cur) => cur.intersection(&frag_dests).cloned().collect(),
            });
        }

        // 5. Inspect active grants for this task.
        let Some(grant_ids) = self.task_grants.get(&req.task_id).cloned() else {
            return self.needs_approval("no grant installed for task");
        };

        let task_dest_state = self.task_destinations.get(&req.task_id).cloned();
        let permit_version = task_dest_state.as_ref().map_or(0, |s| s.permit_version);

        // Fast-path cache check across current revocation versions.
        let mut saw_revoked: Option<String> = None;
        let mut last_deny: Option<PolicyDenyReason> = None;
        for gid in &grant_ids {
            let Some(grant) = self.grants_by_id.get(gid) else {
                continue;
            };
            if grant.revoked {
                saw_revoked = Some(
                    grant
                        .revoke_reason
                        .clone()
                        .unwrap_or_else(|| "revoked".to_string()),
                );
                continue;
            }
            if let Some(exp) = grant.expires_at_ms
                && now_ms > exp
            {
                last_deny = Some(PolicyDenyReason::GrantExpired {
                    expired_at_ms: exp,
                    now_ms,
                });
                continue;
            }
            if grant.dimensions.project_id != req.project_id {
                last_deny = Some(PolicyDenyReason::CrossProjectAccess {
                    grant_project: grant.dimensions.project_id.clone(),
                    request_project: req.project_id.clone(),
                });
                continue;
            }
            if !grant
                .dimensions
                .workspace_paths
                .iter()
                .any(|p| path_is_within(&norm_path, p))
            {
                last_deny = Some(PolicyDenyReason::WorkspacePathOutOfScope {
                    path: norm_path.clone(),
                });
                continue;
            }
            if !grant.dimensions.allowed_tools.contains(&req.tool_name) {
                last_deny = Some(PolicyDenyReason::ToolNotAllowed {
                    tool_name: req.tool_name.clone(),
                });
                continue;
            }
            if req.requires_write && !grant.dimensions.write_permitted {
                last_deny = Some(PolicyDenyReason::WriteNotPermitted);
                continue;
            }
            if req.cost_tier > grant.dimensions.max_cost_tier {
                last_deny = Some(PolicyDenyReason::CostTierExceeded {
                    allowed: grant.dimensions.max_cost_tier,
                    requested: req.cost_tier,
                });
                continue;
            }

            // Intersect grant destinations with persisted task restriction and fragment labels.
            let mut effective_dests = grant.dimensions.allowed_destinations.clone();
            if let Some(ref ts) = task_dest_state {
                effective_dests = effective_dests
                    .intersection(&ts.allowed_destinations)
                    .cloned()
                    .collect();
            }
            if let Some(ref fd) = fragment_dest_intersection {
                effective_dests = effective_dests.intersection(fd).cloned().collect();
            }
            if !effective_dests.contains(&norm_dest) {
                let restricted_block = req.is_external_send
                    && task_dest_state
                        .as_ref()
                        .is_some_and(|ts| ts.has_restricted_data);
                last_deny = Some(if restricted_block {
                    PolicyDenyReason::RestrictedContextBlocksExternalSend {
                        destination: norm_dest.clone(),
                    }
                } else {
                    PolicyDenyReason::DestinationNotAllowed {
                        destination: norm_dest.clone(),
                    }
                });
                continue;
            }

            let cache_key = AuthorizationCacheKey {
                project_id: req.project_id.clone(),
                workspace_path: norm_path,
                destination_domain: norm_dest,
                tool_name: req.tool_name.clone(),
                requires_write: req.requires_write,
                cost_tier: req.cost_tier,
                policy_version: req.policy_version,
                revocation_version: grant.revocation_version,
                tool_version: req.tool_version.clone(),
                purpose: req.purpose.clone(),
            };
            let key_pair = (req.task_id.clone(), cache_key);
            if let Some(cached) = self.cache.get(&key_pair)
                && cached.policy_version == req.policy_version
                && cached.revocation_version == grant.revocation_version
                && cached.expires_at_ms.is_none_or(|exp| now_ms <= exp)
            {
                return PolicyDecision::Allow {
                    grant_id: cached.grant_id.clone(),
                    reused_from_cache: true,
                    prompt_required: false,
                    policy_version: req.policy_version,
                    revocation_version: grant.revocation_version,
                    permit_version,
                };
            }

            self.cache.insert(
                key_pair,
                CachedDecision {
                    grant_id: grant.grant_id.clone(),
                    expires_at_ms: grant.expires_at_ms,
                    policy_version: req.policy_version,
                    revocation_version: grant.revocation_version,
                },
            );
            return PolicyDecision::Allow {
                grant_id: grant.grant_id.clone(),
                reused_from_cache: false,
                prompt_required: false,
                policy_version: req.policy_version,
                revocation_version: grant.revocation_version,
                permit_version,
            };
        }

        if let Some(reason) = saw_revoked {
            return PolicyDecision::Block {
                reason: PolicyDenyReason::GrantRevoked { reason },
            };
        }
        if let Some(reason) = last_deny {
            return PolicyDecision::Deny { reason };
        }
        self.needs_approval("no matching grant covers requested scope")
    }

    /// Revokes all grants on `task_id` and blocks ONLY `task_id` plus its transitive dependents.
    /// Unaffected tasks and their cached grants remain untouched (§9.3).
    pub fn revoke_task_grant(
        &mut self,
        task_id: &str,
        reason: impl Into<String>,
    ) -> RevocationReport {
        let reason = reason.into();
        self.global_revocation_version = self.global_revocation_version.saturating_add(1);
        let new_ver = self.global_revocation_version;

        let affected_tasks = self.collect_task_and_dependents(task_id);
        let mut revoked_grant_ids = Vec::new();
        let mut blocked_dependents = Vec::new();

        for t in &affected_tasks {
            self.blocked_tasks
                .insert(t.clone(), (task_id.to_string(), reason.clone()));
            if t != task_id {
                blocked_dependents.push(t.clone());
            }
            if let Some(gids) = self.task_grants.get(t) {
                for gid in gids {
                    if let Some(grant) = self.grants_by_id.get_mut(gid) {
                        grant.revoked = true;
                        grant.revoke_reason = Some(reason.clone());
                        grant.revocation_version = new_ver;
                        revoked_grant_ids.push(gid.clone());
                    }
                }
            }
        }

        let before = self.cache.len();
        self.cache
            .retain(|(cached_task, _), _| !affected_tasks.contains(cached_task));
        let invalidated_cache_entries = before.saturating_sub(self.cache.len());

        RevocationReport {
            revoked_task_id: task_id.to_string(),
            revoked_grant_ids,
            blocked_dependents,
            invalidated_cache_entries,
            new_revocation_version: new_ver,
        }
    }

    /// Returns `true` when `task_id` is currently blocked by a revocation (directly or via dependency).
    #[must_use]
    pub fn is_task_blocked(&self, task_id: &str) -> bool {
        self.blocked_tasks.contains_key(task_id)
    }

    /// Returns the persisted destination state for `task_id`.
    #[must_use]
    pub fn task_destination_state(&self, task_id: &str) -> Option<&TaskDestinationState> {
        self.task_destinations.get(task_id)
    }

    fn collect_task_and_dependents(&self, root: &str) -> BTreeSet<String> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(root.to_string());
        queue.push_back(root.to_string());
        while let Some(cur) = queue.pop_front() {
            if let Some(deps) = self.dependents.get(&cur) {
                for dep in deps {
                    if visited.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }
        visited
    }

    fn needs_approval(&mut self, summary: &str) -> PolicyDecision {
        self.next_prompt_seq = self.next_prompt_seq.saturating_add(1);
        self.prompts_issued = self.prompts_issued.saturating_add(1);
        PolicyDecision::NeedsApproval {
            missing_summary: summary.to_string(),
            prompt_id: format!("prompt_{}", self.next_prompt_seq),
        }
    }
}

fn require_non_empty(field: &str, value: &str) -> Result<String, PolicyError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_domain(raw: &str) -> Result<String, PolicyError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err(PolicyError::InvalidInput(
            "destination domain must not be empty".to_string(),
        ));
    }
    if trimmed.contains('/') || trimmed.contains(' ') || trimmed.contains('\0') {
        return Err(PolicyError::InvalidInput(format!(
            "invalid destination domain '{raw}'"
        )));
    }
    Ok(trimmed)
}

fn normalize_workspace_path(raw: &str) -> Result<String, PolicyError> {
    let replaced = raw.trim().replace('\\', "/");
    if replaced.is_empty() || replaced.contains('\0') {
        return Err(PolicyError::InvalidInput(format!(
            "invalid workspace path '{raw}'"
        )));
    }
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    let stripped = s.trim_end_matches('/');
    let normalized = if stripped.is_empty() { "." } else { stripped };
    for seg in normalized.split('/') {
        if seg == ".." {
            return Err(PolicyError::InvalidInput(format!(
                "path traversal rejected: '{raw}'"
            )));
        }
    }
    Ok(normalized.to_string())
}

fn path_is_within(candidate: &str, scope: &str) -> bool {
    if scope == "." {
        return true;
    }
    if candidate == scope {
        return true;
    }
    candidate
        .strip_prefix(scope)
        .is_some_and(|rest| rest.starts_with('/'))
}
