//! Controlled egress gate, per-request permits, credential isolation, quota accounting,
//! stop barrier, domain cooldown, and loopback countable fake endpoint for Synoe Phase 0.5/1.
//!
//! # Module Metadata (V1.1.2 §20.3)
//! - **Responsibility**: Enforce single-gate outbound model egress with per-request permits,
//!   strict free-vs-paid credential isolation, atomic global/root-task quota reservation,
//!   deterministic stop-before-flush barrier, unknown-usage/fault-budget accounting (U01/L05),
//!   locked-model enforcement (U07), domain cooldown with single half-open probe, and a
//!   loopback `CountableFakeEndpoint` for request-count and L07 extra-call audits.
//! - **Single Owner**: `axon-gateway::controlled_egress` (state held inside `ControlledEgressGate`).
//! - **Allowed Callers**: Gateway transport/router callers and integration tests holding an
//!   authorized `EgressPermit`. Unpermitted callers and `FreePool` senders have zero access to
//!   paid credentials.
//! - **Failure Modes**: Missing/duplicate/expired permit, stale generation, stop barrier closed,
//!   unauthorized project destination, model-lock violation or locked-model unavailability (U07),
//!   insufficient global or root-task quota/call budget, domain cooldown / half-open probe busy,
//!   concurrency limit reached, credential isolation violation, blocked unknown-request replay,
//!   and loopback HTTP transport failures.
//! - **Recovery Command**: `cargo test -p axon-gateway --locked --offline`
//! - **Tests**: `crates/axon-gateway/tests/controlled_egress_e2e.rs`

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use crate::{CancelToken, parse_retry_after_at};

const HEADER_PERMIT_ID: &str = "x-axon-permit-id";
const HEADER_TASK_ID: &str = "x-axon-task-id";
const HEADER_ATTEMPT_ID: &str = "x-axon-attempt-id";
const HEADER_COMMAND_ID: &str = "x-axon-command-id";
const HEADER_GENERATION: &str = "x-axon-generation";
const HEADER_PROJECT_ID: &str = "x-axon-project-id";
const HEADER_MODEL_ID: &str = "x-axon-model-id";
const HEADER_COST_TIER: &str = "x-axon-cost-tier";
const HEADER_PURPOSE: &str = "x-axon-purpose";

const FORBIDDEN_PAID_HEADERS: &[&str] = &[
    "x-paid-credential",
    "x-axon-paid-key",
    "x-axon-paid-credential",
    "x-billing-account",
];

/// Returns current wall-clock Unix time in milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Billing tier associated with an egress permit and sender identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostTier {
    /// Isolated zero-paid-path free resource pool.
    FreePool,
    /// Billable or unknown-liability resource requiring explicit authorization.
    Paid,
}

impl CostTier {
    /// Canonical wire label for HTTP headers and audit records.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FreePool => "free_pool",
            Self::Paid => "paid",
        }
    }
}

/// Traffic priority class used for U07 locked-model handling and slot arbitration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrafficClass {
    /// Interactive user-facing request.
    Foreground,
    /// Background, scheduled, or retry work.
    Background,
}

/// Explicit purpose classification carried on every permit and outbound HTTP request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPurpose {
    Foreground,
    Planning,
    Routing,
    Execution,
    Review,
    Summary,
    Retry,
    Probe,
    Background,
    Custom(String),
}

impl RequestPurpose {
    /// Returns the canonical lowercase label sent in `x-axon-purpose`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Foreground => "foreground",
            Self::Planning => "planning",
            Self::Routing => "routing",
            Self::Execution => "execution",
            Self::Review => "review",
            Self::Summary => "summary",
            Self::Retry => "retry",
            Self::Probe => "probe",
            Self::Background => "background",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Returns `true` for planning or routing calls tracked by L07.
    #[must_use]
    pub const fn is_planning_or_routing(&self) -> bool {
        matches!(self, Self::Planning | Self::Routing)
    }
}

/// Lifecycle stage tracked by the stop barrier for every managed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressStage {
    Queued,
    PostReserve,
    PreSend,
    MidStream,
    Completed,
    Cancelled,
    Unknown,
}

impl EgressStage {
    /// Returns `true` while the request has not reached a terminal state.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::PostReserve | Self::PreSend | Self::MidStream
        )
    }
}

/// Action mandated by U07 when a locked model is rate-limited or unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockedModelAction {
    /// Foreground callers receive an immediate error without silent fallback.
    ImmediateError,
    /// Background callers enter cooldown honoring server `Retry-After`.
    BackgroundCooldown {
        retry_until_ms: u64,
        retry_after_ms: u64,
    },
}

/// Model-selection policy enforced at the egress boundary (§6.3, U07).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLockPolicy {
    /// Strictly pinned to one model ID; silent substitution is forbidden.
    Locked(String),
    /// Restricted to an explicit allow-list of model IDs.
    Allowed(BTreeSet<String>),
    /// Any model authorized for the project.
    #[default]
    AnyAuthorized,
}

/// Single-use, generation-bound egress authorization permit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct EgressPermit {
    pub permit_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub command_id: String,
    pub generation: u64,
    pub project_id: String,
    pub model_id: String,
    pub cost_tier: CostTier,
    pub max_tokens: u64,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub purpose: RequestPurpose,
}

impl EgressPermit {
    /// Validates static structural invariants and expiry against `now_ms`.
    pub fn validate(&self, now_ms: u64) -> Result<(), EgressError> {
        for (name, val) in [
            ("permit_id", self.permit_id.as_str()),
            ("task_id", self.task_id.as_str()),
            ("attempt_id", self.attempt_id.as_str()),
            ("command_id", self.command_id.as_str()),
            ("project_id", self.project_id.as_str()),
            ("model_id", self.model_id.as_str()),
        ] {
            if val.trim().is_empty() {
                return Err(EgressError::InvalidPermit {
                    reason: format!("{name} must not be empty"),
                });
            }
        }
        if self.generation == 0 {
            return Err(EgressError::InvalidPermit {
                reason: "generation must be >= 1".to_string(),
            });
        }
        if self.max_tokens == 0 {
            return Err(EgressError::InvalidPermit {
                reason: "max_tokens must be >= 1".to_string(),
            });
        }
        if self.expires_at_ms <= self.issued_at_ms {
            return Err(EgressError::InvalidPermit {
                reason: "expires_at_ms must be greater than issued_at_ms".to_string(),
            });
        }
        if now_ms >= self.expires_at_ms {
            return Err(EgressError::ExpiredPermit {
                permit_id: self.permit_id.clone(),
                now_ms,
                expires_at_ms: self.expires_at_ms,
            });
        }
        Ok(())
    }
}

/// Deterministic errors produced by [`ControlledEgressGate`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EgressError {
    #[error("missing egress permit")]
    MissingPermit,
    #[error("invalid egress permit: {reason}")]
    InvalidPermit { reason: String },
    #[error("duplicate or already-used permit '{permit_id}'")]
    DuplicatePermit { permit_id: String },
    #[error("expired permit '{permit_id}': now_ms={now_ms} >= expires_at_ms={expires_at_ms}")]
    ExpiredPermit {
        permit_id: String,
        now_ms: u64,
        expires_at_ms: u64,
    },
    #[error(
        "stale generation for permit '{permit_id}': permit={permit_generation}, current={current_generation}"
    )]
    StaleGeneration {
        permit_id: String,
        permit_generation: u64,
        current_generation: u64,
    },
    #[error("egress stopped at {stop_confirmed_at_ms}ms (stage={stage})")]
    Stopped {
        stop_confirmed_at_ms: u64,
        stage: String,
    },
    #[error("unauthorized destination '{domain}' for project '{project_id}'")]
    UnauthorizedDestination { project_id: String, domain: String },
    #[error("model lock violation: locked='{locked_model}', requested='{requested_model}'")]
    ModelLockViolation {
        locked_model: String,
        requested_model: String,
    },
    #[error("locked model '{model_id}' unavailable for {traffic_class:?}: {action:?}")]
    LockedModelUnavailable {
        model_id: String,
        traffic_class: TrafficClass,
        action: LockedModelAction,
    },
    #[error("insufficient token quota in {scope}: needed={needed}, available={available}")]
    InsufficientQuota {
        scope: String,
        needed: u64,
        available: u64,
    },
    #[error("insufficient call quota in {scope}: available={available}")]
    InsufficientCallQuota { scope: String, available: u64 },
    #[error(
        "domain '{domain}' cooling down until {retry_until_ms}ms (half_open_busy={half_open_busy})"
    )]
    DomainCoolingDown {
        domain: String,
        retry_until_ms: u64,
        half_open_busy: bool,
    },
    #[error("concurrency limit reached for domain '{domain}': active={active}, limit={limit}")]
    ConcurrencyLimitReached {
        domain: String,
        active: usize,
        limit: usize,
    },
    #[error("paid route is disabled or unauthorized")]
    PaidRouteDisabled,
    #[error("credential isolation violation: {reason}")]
    CredentialIsolationViolation { reason: String },
    #[error("replay blocked for unknown-usage request '{request_id}'")]
    UnknownRequestReplayBlocked { request_id: String },
    #[error("paid or unknown reservation '{permit_id}' cannot be auto-released on timeout")]
    AutoReleaseForbidden { permit_id: String },
    #[error("unknown reservation '{permit_id}'")]
    UnknownReservation { permit_id: String },
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid generation transition: requested={requested}, current={current}")]
    InvalidGenerationTransition { requested: u64, current: u64 },
    #[error("transport error: {0}")]
    Transport(String),
}

/// Paid-tier credential container with redacted `Debug` output.
///
/// Physically disjoint from [`FreePoolCredentials`] so `FreePoolSender` has no type-level
/// or runtime access to paid secrets.
#[derive(Clone, PartialEq, Eq)]
pub struct PaidCredentials {
    bearer_token: String,
}

impl PaidCredentials {
    /// Creates a new [`PaidCredentials`] handle from an explicit secret string.
    #[must_use]
    pub fn new(bearer_token: impl Into<String>) -> Self {
        Self {
            bearer_token: bearer_token.into(),
        }
    }

    /// Returns the raw paid header value for authorized paid-sender audit checks.
    #[must_use]
    pub fn bearer_header_value(&self) -> String {
        format!("Bearer {}", self.bearer_token)
    }
}

impl fmt::Debug for PaidCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaidCredentials")
            .field("bearer_token", &"[REDACTED]")
            .finish()
    }
}

/// Free-pool credential container with redacted `Debug` output.
///
/// Contains zero reference to [`PaidCredentials`] or host environment variables.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FreePoolCredentials {
    free_bearer_token: Option<String>,
}

impl FreePoolCredentials {
    /// Creates credentials for an unauthenticated isolated free endpoint.
    #[must_use]
    pub const fn anonymous() -> Self {
        Self {
            free_bearer_token: None,
        }
    }

    /// Creates credentials holding only an isolated free-pool token.
    #[must_use]
    pub fn with_free_token(token: impl Into<String>) -> Self {
        Self {
            free_bearer_token: Some(token.into()),
        }
    }

    /// Returns the free-tier bearer token if configured.
    #[must_use]
    pub fn free_bearer_token(&self) -> Option<&str> {
        self.free_bearer_token.as_deref()
    }
}

impl fmt::Debug for FreePoolCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FreePoolCredentials")
            .field(
                "free_bearer_token",
                &self.free_bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Simulated host credential vault holding a visible paid credential alongside optional
/// free-pool credentials. Calling [`Self::free_pool_credentials`] returns a strictly isolated
/// handle with zero reference to the paid credential.
#[derive(Clone, Default)]
pub struct HostCredentialVault {
    paid: Option<PaidCredentials>,
    free: FreePoolCredentials,
}

impl HostCredentialVault {
    /// Builds a host vault with optional paid and free-pool credentials.
    #[must_use]
    pub fn new(paid: Option<PaidCredentials>, free: FreePoolCredentials) -> Self {
        Self { paid, free }
    }

    /// Returns the strictly isolated free-pool credentials (never contains paid secrets).
    #[must_use]
    pub fn free_pool_credentials(&self) -> FreePoolCredentials {
        self.free.clone()
    }

    /// Returns whether a paid credential is visible in the host vault.
    #[must_use]
    pub fn has_paid_credential(&self) -> bool {
        self.paid.is_some()
    }
}

impl fmt::Debug for HostCredentialVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostCredentialVault")
            .field("has_paid_credential", &self.paid.is_some())
            .field("free", &self.free)
            .finish()
    }
}

/// Isolated free-pool HTTP sender holding ONLY [`FreePoolCredentials`].
#[derive(Debug, Clone)]
pub struct FreePoolSender {
    creds: FreePoolCredentials,
}

impl FreePoolSender {
    /// Constructs a sender scoped strictly to [`FreePoolCredentials`].
    #[must_use]
    pub const fn new(creds: FreePoolCredentials) -> Self {
        Self { creds }
    }

    fn apply_headers(
        &self,
        headers: &mut http::HeaderMap,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<(), EgressError> {
        for (name, value) in extra_headers {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "authorization" || FORBIDDEN_PAID_HEADERS.contains(&lower.as_str()) {
                return Err(EgressError::CredentialIsolationViolation {
                    reason: format!("free_pool sender forbids caller-supplied header '{name}'"),
                });
            }
            let hn = HeaderName::from_bytes(lower.as_bytes()).map_err(|e| {
                EgressError::CredentialIsolationViolation {
                    reason: format!("invalid header name '{name}': {e}"),
                }
            })?;
            let hv = HeaderValue::from_str(value).map_err(|e| {
                EgressError::CredentialIsolationViolation {
                    reason: format!("invalid header value for '{name}': {e}"),
                }
            })?;
            headers.insert(hn, hv);
        }
        if let Some(token) = self.creds.free_bearer_token() {
            let hv = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|e| {
                EgressError::CredentialIsolationViolation {
                    reason: format!("invalid free bearer token header: {e}"),
                }
            })?;
            headers.insert(AUTHORIZATION, hv);
        }
        Ok(())
    }
}

/// Token and call quota ceiling for a global pool or root task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct QuotaLimits {
    pub max_tokens: u64,
    pub max_calls: u64,
}

impl QuotaLimits {
    /// Returns a zeroed quota (denies all requests).
    #[must_use]
    pub const fn zero() -> Self {
        Self {
            max_tokens: 0,
            max_calls: 0,
        }
    }
}

/// Conservation-checked accounting state for a global pool or root task (§6.5–6.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PoolQuotaState {
    pub limits: QuotaLimits,
    pub effective_used_tokens: u64,
    pub known_fault_tokens: u64,
    pub reserved_tokens: u64,
    pub unknown_estimate_tokens: u64,
    pub used_calls: u64,
    pub reserved_calls: u64,
    pub unknown_calls: u64,
}

impl PoolQuotaState {
    /// Creates an empty quota state with the supplied limits.
    #[must_use]
    pub const fn new(limits: QuotaLimits) -> Self {
        Self {
            limits,
            effective_used_tokens: 0,
            known_fault_tokens: 0,
            reserved_tokens: 0,
            unknown_estimate_tokens: 0,
            used_calls: 0,
            reserved_calls: 0,
            unknown_calls: 0,
        }
    }

    /// Total committed tokens across effective usage, known faults, active reservations,
    /// and retained unknown estimates.
    #[must_use]
    pub const fn committed_tokens(&self) -> u64 {
        self.effective_used_tokens
            .saturating_add(self.known_fault_tokens)
            .saturating_add(self.reserved_tokens)
            .saturating_add(self.unknown_estimate_tokens)
    }

    /// Remaining unallocated token balance.
    #[must_use]
    pub const fn available_tokens(&self) -> u64 {
        self.limits
            .max_tokens
            .saturating_sub(self.committed_tokens())
    }

    /// Total committed calls across settled, in-flight reserved, and unknown calls.
    #[must_use]
    pub const fn committed_calls(&self) -> u64 {
        self.used_calls
            .saturating_add(self.reserved_calls)
            .saturating_add(self.unknown_calls)
    }

    /// Remaining unallocated call count.
    #[must_use]
    pub const fn available_calls(&self) -> u64 {
        self.limits.max_calls.saturating_sub(self.committed_calls())
    }

    fn check_reserve(&self, scope: &str, tokens: u64) -> Result<(), EgressError> {
        let avail_calls = self.available_calls();
        if avail_calls < 1 {
            return Err(EgressError::InsufficientCallQuota {
                scope: scope.to_string(),
                available: avail_calls,
            });
        }
        let avail_tokens = self.available_tokens();
        if avail_tokens < tokens {
            return Err(EgressError::InsufficientQuota {
                scope: scope.to_string(),
                needed: tokens,
                available: avail_tokens,
            });
        }
        Ok(())
    }

    fn apply_reserve(&mut self, tokens: u64) {
        self.reserved_tokens = self.reserved_tokens.saturating_add(tokens);
        self.reserved_calls = self.reserved_calls.saturating_add(1);
    }

    fn apply_unknown_estimate(&mut self, reserved_tokens: u64) {
        self.reserved_tokens = self.reserved_tokens.saturating_sub(reserved_tokens);
        self.unknown_estimate_tokens = self.unknown_estimate_tokens.saturating_add(reserved_tokens);
        self.reserved_calls = self.reserved_calls.saturating_sub(1);
        self.unknown_calls = self.unknown_calls.saturating_add(1);
    }

    fn apply_release_not_sent(&mut self, reserved_tokens: u64) {
        self.reserved_tokens = self.reserved_tokens.saturating_sub(reserved_tokens);
        self.reserved_calls = self.reserved_calls.saturating_sub(1);
    }

    fn apply_settlement(
        &mut self,
        from_unknown_bucket: bool,
        held_tokens: u64,
        actual_tokens: u64,
        is_fault: bool,
    ) {
        if from_unknown_bucket {
            self.unknown_estimate_tokens = self.unknown_estimate_tokens.saturating_sub(held_tokens);
            self.unknown_calls = self.unknown_calls.saturating_sub(1);
        } else {
            self.reserved_tokens = self.reserved_tokens.saturating_sub(held_tokens);
            self.reserved_calls = self.reserved_calls.saturating_sub(1);
        }
        if is_fault {
            self.known_fault_tokens = self.known_fault_tokens.saturating_add(actual_tokens);
        } else {
            self.effective_used_tokens = self.effective_used_tokens.saturating_add(actual_tokens);
        }
        self.used_calls = self.used_calls.saturating_add(1);
    }
}

/// Provenance of a settlement receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptSource {
    ProviderResponse,
    ProviderLateSettlement,
    ManualReconciliation,
}

/// Status of an individual permit reservation in the egress ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationStatus {
    /// Actively reserved prior to settlement.
    Reserved,
    /// Free-pool unknown usage retained as conservative upper-bound estimate (U01/L05).
    UnknownConservativeEstimate,
    /// Paid-tier unknown usage held until trusted bill or manual reconciliation (U01).
    UnknownHeldForReconciliation,
    /// Settled once by a trusted receipt.
    Settled {
        actual_tokens: u64,
        refunded_tokens: u64,
        is_fault: bool,
        source: ReceiptSource,
        receipt_id: String,
    },
    /// Proven not accepted / not sent before execution.
    ReleasedNotSent { reason: String },
}

/// Immutable-keyed audit record stored for every reserved permit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReservationRecord {
    pub permit_id: String,
    pub task_id: String,
    pub root_task_id: String,
    pub attempt_id: String,
    pub command_id: String,
    pub generation: u64,
    pub project_id: String,
    pub model_id: String,
    pub domain: String,
    pub cost_tier: CostTier,
    pub purpose: RequestPurpose,
    pub reserved_tokens: u64,
    pub stage: EgressStage,
    pub status: ReservationStatus,
    pub created_at_ms: u64,
    pub is_half_open_probe: bool,
}

/// Settlement receipt used to reconcile a reserved or unknown-usage entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SettlementReceipt {
    pub receipt_id: String,
    pub permit_id: String,
    pub actual_tokens: u64,
    pub is_fault: bool,
    pub source: ReceiptSource,
    pub settled_at_ms: u64,
}

/// Outcome of applying a [`SettlementReceipt`] to the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettlementOutcome {
    Settled {
        permit_id: String,
        previous_held_tokens: u64,
        actual_tokens: u64,
        refunded_tokens: u64,
    },
    DuplicateNoop {
        permit_id: String,
        receipt_id: String,
    },
    ConflictIgnored {
        permit_id: String,
        receipt_id: String,
        existing_actual_tokens: u64,
        incoming_actual_tokens: u64,
    },
}

/// Serializable snapshot preserving quotas, reservations, unknown requests, and stop state
/// across simulated restarts (§6.4, §6.6, U01).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct QuotaSnapshot {
    pub current_generation: u64,
    pub stopped: bool,
    pub stop_confirmed_at_ms: Option<u64>,
    pub free_global_quota: PoolQuotaState,
    pub paid_global_quota: PoolQuotaState,
    pub root_task_quotas: BTreeMap<String, PoolQuotaState>,
    pub task_roots: BTreeMap<String, String>,
    pub used_permits: BTreeSet<String>,
    pub unknown_request_ids: BTreeSet<String>,
    pub reservations: BTreeMap<String, ReservationRecord>,
    pub settled_receipts: BTreeMap<String, SettlementReceipt>,
    pub paid_route_request_count: u64,
    pub free_route_request_count: u64,
}

/// Reason a domain entered cooldown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownReason {
    RateLimited429,
    Consecutive502,
}

/// Observable snapshot of a domain's circuit-breaker / cooldown state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainHealthSnapshot {
    Closed,
    Open {
        retry_until_ms: u64,
        reason: CooldownReason,
    },
    HalfOpen {
        active_probe_permit_id: Option<String>,
    },
}

/// Domain concurrency and cooldown policy (§6.4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CooldownConfig {
    pub max_concurrency_per_domain: usize,
    pub failure_502_threshold: u32,
    pub failure_502_window_ms: u64,
    pub failure_502_cooldown_ms: u64,
    pub rate_limit_initial_backoff_ms: u64,
    pub rate_limit_max_backoff_ms: u64,
}

impl Default for CooldownConfig {
    fn default() -> Self {
        Self {
            max_concurrency_per_domain: 1,
            failure_502_threshold: 3,
            failure_502_window_ms: 30_000,
            failure_502_cooldown_ms: 60_000,
            rate_limit_initial_backoff_ms: 5_000,
            rate_limit_max_backoff_ms: 120_000,
        }
    }
}

/// Per-request snapshot emitted in [`StopReport`] when the stop barrier closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct InFlightRequestSnapshot {
    pub permit_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub command_id: String,
    pub generation: u64,
    pub domain: String,
    pub cost_tier: CostTier,
    pub stage: EgressStage,
    pub reserved_tokens: u64,
    pub created_at_ms: u64,
}

/// Deterministic report returned by [`ControlledEgressGate::confirm_stop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct StopReport {
    pub stop_confirmed_at_ms: u64,
    pub revoked_generation: u64,
    pub new_generation: u64,
    pub in_flight: Vec<InFlightRequestSnapshot>,
    pub storage_flush_invoked_after_close: bool,
}

/// Configuration for [`ControlledEgressGate`].
#[derive(Debug, Clone)]
pub struct ControlledEgressConfig {
    pub initial_generation: u64,
    pub free_global_quota: QuotaLimits,
    pub paid_global_quota: QuotaLimits,
    pub default_root_task_quota: Option<QuotaLimits>,
    pub project_allowed_domains: BTreeMap<String, BTreeSet<String>>,
    pub project_model_policies: BTreeMap<String, ModelLockPolicy>,
    pub default_model_policy: ModelLockPolicy,
    pub cooldown: CooldownConfig,
    pub paid_route_enabled: bool,
}

impl Default for ControlledEgressConfig {
    fn default() -> Self {
        Self {
            initial_generation: 1,
            free_global_quota: QuotaLimits {
                max_tokens: 200_000,
                max_calls: 100,
            },
            paid_global_quota: QuotaLimits::zero(),
            default_root_task_quota: None,
            project_allowed_domains: BTreeMap::new(),
            project_model_policies: BTreeMap::new(),
            default_model_policy: ModelLockPolicy::AnyAuthorized,
            cooldown: CooldownConfig::default(),
            paid_route_enabled: false,
        }
    }
}

/// Reservation token returned by [`ControlledEgressGate::reserve`].
#[derive(Debug, Clone)]
pub struct ReservedHandle {
    pub permit: EgressPermit,
    pub domain: String,
    pub traffic_class: TrafficClass,
    pub cancel_token: CancelToken,
    pub is_half_open_probe: bool,
}

/// Response returned from [`ControlledEgressGate::execute_http_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    pub sent_at_ms: u64,
    pub permit_id: String,
}

#[derive(Debug, Clone, Default)]
struct DomainState {
    active_permits: BTreeSet<String>,
    consecutive_502_ms: Vec<u64>,
    rate_limit_strikes: u32,
    open_until_ms: Option<u64>,
    open_reason: Option<CooldownReason>,
    half_open: bool,
    active_probe_permit_id: Option<String>,
}

impl DomainState {
    fn snapshot(&mut self, now_ms: u64) -> DomainHealthSnapshot {
        if let Some(until) = self.open_until_ms {
            if now_ms >= until {
                self.open_until_ms = None;
                self.open_reason = None;
                self.half_open = true;
            } else {
                return DomainHealthSnapshot::Open {
                    retry_until_ms: until,
                    reason: self.open_reason.unwrap_or(CooldownReason::Consecutive502),
                };
            }
        }
        if self.half_open {
            return DomainHealthSnapshot::HalfOpen {
                active_probe_permit_id: self.active_probe_permit_id.clone(),
            };
        }
        DomainHealthSnapshot::Closed
    }
}

#[derive(Debug)]
struct QueuedEntry {
    permit: EgressPermit,
    domain: String,
    cancel_token: CancelToken,
    enqueued_at_ms: u64,
}

#[derive(Debug)]
struct GateInner {
    current_generation: u64,
    stopped: bool,
    stop_confirmed_at_ms: Option<u64>,
    free_global_quota: PoolQuotaState,
    paid_global_quota: PoolQuotaState,
    root_task_quotas: BTreeMap<String, PoolQuotaState>,
    task_roots: BTreeMap<String, String>,
    used_permits: BTreeSet<String>,
    unknown_request_ids: BTreeSet<String>,
    reservations: BTreeMap<String, ReservationRecord>,
    settled_receipts: BTreeMap<String, SettlementReceipt>,
    queued: BTreeMap<String, QueuedEntry>,
    cancel_tokens: BTreeMap<String, CancelToken>,
    domains: BTreeMap<String, DomainState>,
    project_model_policies: BTreeMap<String, ModelLockPolicy>,
    paid_route_request_count: u64,
    free_route_request_count: u64,
}

/// Thread-safe single-owner egress gate enforcing all Phase 0.5/1算力防线 invariants.
#[derive(Clone)]
pub struct ControlledEgressGate {
    config: Arc<ControlledEgressConfig>,
    free_sender: FreePoolSender,
    paid_sender_token: Option<PaidCredentials>,
    inner: Arc<Mutex<GateInner>>,
    handoff_lock: Arc<AsyncMutex<()>>,
}

impl fmt::Debug for ControlledEgressGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("ControlledEgressGate")
            .field("current_generation", &guard.current_generation)
            .field("stopped", &guard.stopped)
            .field("stop_confirmed_at_ms", &guard.stop_confirmed_at_ms)
            .field("paid_route_enabled", &self.config.paid_route_enabled)
            .field("has_paid_sender", &self.paid_sender_token.is_some())
            .finish()
    }
}

impl ControlledEgressGate {
    /// Creates a new [`ControlledEgressGate`] with strictly isolated [`FreePoolCredentials`].
    pub fn new(
        config: ControlledEgressConfig,
        free_credentials: FreePoolCredentials,
    ) -> Result<Self, EgressError> {
        if config.initial_generation == 0 {
            return Err(EgressError::InvalidConfig(
                "initial_generation must be >= 1".to_string(),
            ));
        }
        if config.cooldown.max_concurrency_per_domain == 0 {
            return Err(EgressError::InvalidConfig(
                "max_concurrency_per_domain must be >= 1".to_string(),
            ));
        }
        if config.cooldown.failure_502_threshold == 0 {
            return Err(EgressError::InvalidConfig(
                "failure_502_threshold must be >= 1".to_string(),
            ));
        }
        let inner = GateInner {
            current_generation: config.initial_generation,
            stopped: false,
            stop_confirmed_at_ms: None,
            free_global_quota: PoolQuotaState::new(config.free_global_quota),
            paid_global_quota: PoolQuotaState::new(config.paid_global_quota),
            root_task_quotas: BTreeMap::new(),
            task_roots: BTreeMap::new(),
            used_permits: BTreeSet::new(),
            unknown_request_ids: BTreeSet::new(),
            reservations: BTreeMap::new(),
            settled_receipts: BTreeMap::new(),
            queued: BTreeMap::new(),
            cancel_tokens: BTreeMap::new(),
            domains: BTreeMap::new(),
            project_model_policies: config.project_model_policies.clone(),
            paid_route_request_count: 0,
            free_route_request_count: 0,
        };
        Ok(Self {
            config: Arc::new(config),
            free_sender: FreePoolSender::new(free_credentials),
            paid_sender_token: None,
            inner: Arc::new(Mutex::new(inner)),
            handoff_lock: Arc::new(AsyncMutex::new(())),
        })
    }

    /// Reconstructs a gate from a persisted [`QuotaSnapshot`] without resetting rolling quotas,
    /// unknown reservations, or used permits.
    pub fn from_snapshot(
        config: ControlledEgressConfig,
        free_credentials: FreePoolCredentials,
        snapshot: QuotaSnapshot,
    ) -> Result<Self, EgressError> {
        let gate = Self::new(config, free_credentials)?;
        {
            let mut inner = gate.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.current_generation = snapshot.current_generation.max(1);
            inner.stopped = snapshot.stopped;
            inner.stop_confirmed_at_ms = snapshot.stop_confirmed_at_ms;
            inner.free_global_quota = snapshot.free_global_quota;
            inner.paid_global_quota = snapshot.paid_global_quota;
            inner.root_task_quotas = snapshot.root_task_quotas;
            inner.task_roots = snapshot.task_roots;
            inner.used_permits = snapshot.used_permits;
            inner.unknown_request_ids = snapshot.unknown_request_ids;
            inner.reservations = snapshot.reservations;
            inner.settled_receipts = snapshot.settled_receipts;
            inner.paid_route_request_count = snapshot.paid_route_request_count;
            inner.free_route_request_count = snapshot.free_route_request_count;
        }
        Ok(gate)
    }

    /// Exports the current quota and reservation ledger for restart persistence.
    #[must_use]
    pub fn export_snapshot(&self) -> QuotaSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        QuotaSnapshot {
            current_generation: inner.current_generation,
            stopped: inner.stopped,
            stop_confirmed_at_ms: inner.stop_confirmed_at_ms,
            free_global_quota: inner.free_global_quota.clone(),
            paid_global_quota: inner.paid_global_quota.clone(),
            root_task_quotas: inner.root_task_quotas.clone(),
            task_roots: inner.task_roots.clone(),
            used_permits: inner.used_permits.clone(),
            unknown_request_ids: inner.unknown_request_ids.clone(),
            reservations: inner.reservations.clone(),
            settled_receipts: inner.settled_receipts.clone(),
            paid_route_request_count: inner.paid_route_request_count,
            free_route_request_count: inner.free_route_request_count,
        }
    }

    /// Registers a root task quota if not already registered (re-registering never resets usage).
    pub fn register_root_task(&self, root_task_id: impl Into<String>, limits: QuotaLimits) {
        let root_id = root_task_id.into();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .task_roots
            .entry(root_id.clone())
            .or_insert_with(|| root_id.clone());
        inner
            .root_task_quotas
            .entry(root_id)
            .or_insert_with(|| PoolQuotaState::new(limits));
    }

    /// Binds a child/subtask ID to its parent's root task quota so descendants share the root
    /// budget and cannot reset or bypass limits.
    pub fn register_child_task(
        &self,
        child_task_id: impl Into<String>,
        parent_task_id: impl Into<String>,
    ) {
        let child = child_task_id.into();
        let parent = parent_task_id.into();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let root = inner
            .task_roots
            .get(&parent)
            .cloned()
            .unwrap_or_else(|| parent.clone());
        inner.task_roots.insert(child, root);
    }

    /// Sets or updates the model-lock policy for a project.
    pub fn set_project_model_policy(&self, project_id: impl Into<String>, policy: ModelLockPolicy) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .project_model_policies
            .insert(project_id.into(), policy);
    }

    /// Returns the current active generation.
    #[must_use]
    pub fn current_generation(&self) -> u64 {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.current_generation
    }

    /// Tracks a request in [`EgressStage::Queued`] so [`Self::confirm_stop`] enumerates it.
    pub fn enqueue_request(
        &self,
        permit: &EgressPermit,
        domain: &str,
        now_ms: u64,
    ) -> Result<CancelToken, EgressError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.stopped {
            return Err(EgressError::Stopped {
                stop_confirmed_at_ms: inner.stop_confirmed_at_ms.unwrap_or(now_ms),
                stage: "queued".to_string(),
            });
        }
        if permit.generation != inner.current_generation {
            return Err(EgressError::StaleGeneration {
                permit_id: permit.permit_id.clone(),
                permit_generation: permit.generation,
                current_generation: inner.current_generation,
            });
        }
        let token = CancelToken::new();
        inner
            .cancel_tokens
            .insert(permit.permit_id.clone(), token.clone());
        inner.queued.insert(
            permit.permit_id.clone(),
            QueuedEntry {
                permit: permit.clone(),
                domain: normalize_domain(domain),
                cancel_token: token.clone(),
                enqueued_at_ms: now_ms,
            },
        );
        Ok(token)
    }

    /// Atomically validates permit, stop barrier, generation, destination authorization,
    /// model-lock policy, global/root-task quota, domain cooldown/half-open probe, and
    /// domain concurrency, then records the reservation.
    pub fn reserve(
        &self,
        permit: Option<EgressPermit>,
        domain: &str,
        traffic_class: TrafficClass,
        now_ms: u64,
    ) -> Result<ReservedHandle, EgressError> {
        let permit = permit.ok_or(EgressError::MissingPermit)?;
        permit.validate(now_ms)?;
        let domain = normalize_domain(domain);

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // 1. Stop barrier
        if inner.stopped {
            inner.queued.remove(&permit.permit_id);
            return Err(EgressError::Stopped {
                stop_confirmed_at_ms: inner.stop_confirmed_at_ms.unwrap_or(now_ms),
                stage: "reserve".to_string(),
            });
        }

        // 2. Generation monotonicity
        if permit.generation != inner.current_generation {
            inner.queued.remove(&permit.permit_id);
            return Err(EgressError::StaleGeneration {
                permit_id: permit.permit_id.clone(),
                permit_generation: permit.generation,
                current_generation: inner.current_generation,
            });
        }

        // 3. Unknown-usage replay prevention
        if inner.unknown_request_ids.contains(&permit.permit_id) {
            return Err(EgressError::UnknownRequestReplayBlocked {
                request_id: permit.permit_id,
            });
        }

        // 4. Duplicate/reused permit check
        if inner.used_permits.contains(&permit.permit_id) {
            return Err(EgressError::DuplicatePermit {
                permit_id: permit.permit_id,
            });
        }

        // 5. Paid route gate
        if permit.cost_tier == CostTier::Paid && !self.config.paid_route_enabled {
            inner.queued.remove(&permit.permit_id);
            return Err(EgressError::PaidRouteDisabled);
        }

        // 6. Project destination authorization
        let allowed_domains = self.config.project_allowed_domains.get(&permit.project_id);
        let destination_ok = allowed_domains.is_some_and(|set| set.contains(&domain));
        if !destination_ok {
            inner.queued.remove(&permit.permit_id);
            return Err(EgressError::UnauthorizedDestination {
                project_id: permit.project_id,
                domain,
            });
        }

        // 7. Model-lock policy enforcement (never silently substitute locked model)
        let model_policy = inner
            .project_model_policies
            .get(&permit.project_id)
            .unwrap_or(&self.config.default_model_policy);
        let is_locked_model = match model_policy {
            ModelLockPolicy::Locked(locked) => {
                if permit.model_id != *locked {
                    let locked_model = locked.clone();
                    inner.queued.remove(&permit.permit_id);
                    return Err(EgressError::ModelLockViolation {
                        locked_model,
                        requested_model: permit.model_id,
                    });
                }
                true
            }
            ModelLockPolicy::Allowed(allowed) => {
                if !allowed.contains(&permit.model_id) {
                    let locked_model = format!("allowed:{allowed:?}");
                    inner.queued.remove(&permit.permit_id);
                    return Err(EgressError::ModelLockViolation {
                        locked_model,
                        requested_model: permit.model_id,
                    });
                }
                false
            }
            ModelLockPolicy::AnyAuthorized => false,
        };

        // 8. Global & root-task quota checks (evaluated before cooldown so quota exhaustion
        //    always reports InsufficientQuota deterministically, e.g., L05).
        match permit.cost_tier {
            CostTier::FreePool => inner
                .free_global_quota
                .check_reserve("global_free_pool", permit.max_tokens)?,
            CostTier::Paid => inner
                .paid_global_quota
                .check_reserve("global_paid_pool", permit.max_tokens)?,
        }

        let root_task_id = inner
            .task_roots
            .get(&permit.task_id)
            .cloned()
            .unwrap_or_else(|| permit.task_id.clone());
        if let Some(root_state) = inner.root_task_quotas.get(&root_task_id) {
            root_state.check_reserve(&format!("root_task:{root_task_id}"), permit.max_tokens)?;
        } else if let Some(default_limits) = self.config.default_root_task_quota {
            let candidate = PoolQuotaState::new(default_limits);
            candidate.check_reserve(&format!("root_task:{root_task_id}"), permit.max_tokens)?;
        }

        // 9. Domain cooldown & single half-open probe gate
        let domain_state = inner.domains.entry(domain.clone()).or_default();
        let health = domain_state.snapshot(now_ms);
        let mut is_half_open_probe = false;
        match health {
            DomainHealthSnapshot::Closed => {}
            DomainHealthSnapshot::Open {
                retry_until_ms,
                reason,
            } => {
                inner.queued.remove(&permit.permit_id);
                if is_locked_model && reason == CooldownReason::RateLimited429 {
                    let action = match traffic_class {
                        TrafficClass::Foreground => LockedModelAction::ImmediateError,
                        TrafficClass::Background => LockedModelAction::BackgroundCooldown {
                            retry_until_ms,
                            retry_after_ms: retry_until_ms.saturating_sub(now_ms),
                        },
                    };
                    return Err(EgressError::LockedModelUnavailable {
                        model_id: permit.model_id,
                        traffic_class,
                        action,
                    });
                }
                return Err(EgressError::DomainCoolingDown {
                    domain,
                    retry_until_ms,
                    half_open_busy: false,
                });
            }
            DomainHealthSnapshot::HalfOpen {
                active_probe_permit_id,
            } => {
                if active_probe_permit_id.is_some() {
                    return Err(EgressError::DomainCoolingDown {
                        domain,
                        retry_until_ms: now_ms,
                        half_open_busy: true,
                    });
                }
                is_half_open_probe = true;
            }
        }

        // 10. Per-domain concurrency limit
        let max_conc = self.config.cooldown.max_concurrency_per_domain;
        if domain_state.active_permits.len() >= max_conc {
            return Err(EgressError::ConcurrencyLimitReached {
                domain,
                active: domain_state.active_permits.len(),
                limit: max_conc,
            });
        }

        // Commit reservation atomically
        domain_state.active_permits.insert(permit.permit_id.clone());
        if is_half_open_probe {
            domain_state.active_probe_permit_id = Some(permit.permit_id.clone());
        }

        inner
            .task_roots
            .entry(permit.task_id.clone())
            .or_insert_with(|| root_task_id.clone());
        if let Some(default_limits) = self.config.default_root_task_quota {
            inner
                .root_task_quotas
                .entry(root_task_id.clone())
                .or_insert_with(|| PoolQuotaState::new(default_limits));
        }

        match permit.cost_tier {
            CostTier::FreePool => inner.free_global_quota.apply_reserve(permit.max_tokens),
            CostTier::Paid => inner.paid_global_quota.apply_reserve(permit.max_tokens),
        }
        if let Some(root_state) = inner.root_task_quotas.get_mut(&root_task_id) {
            root_state.apply_reserve(permit.max_tokens);
        }

        inner.used_permits.insert(permit.permit_id.clone());
        let cancel_token = inner
            .queued
            .remove(&permit.permit_id)
            .map(|q| q.cancel_token)
            .unwrap_or_default();
        inner
            .cancel_tokens
            .insert(permit.permit_id.clone(), cancel_token.clone());

        inner.reservations.insert(
            permit.permit_id.clone(),
            ReservationRecord {
                permit_id: permit.permit_id.clone(),
                task_id: permit.task_id.clone(),
                root_task_id,
                attempt_id: permit.attempt_id.clone(),
                command_id: permit.command_id.clone(),
                generation: permit.generation,
                project_id: permit.project_id.clone(),
                model_id: permit.model_id.clone(),
                domain: domain.clone(),
                cost_tier: permit.cost_tier,
                purpose: permit.purpose.clone(),
                reserved_tokens: permit.max_tokens,
                stage: EgressStage::PostReserve,
                status: ReservationStatus::Reserved,
                created_at_ms: now_ms,
                is_half_open_probe,
            },
        );

        Ok(ReservedHandle {
            permit,
            domain,
            traffic_class,
            cancel_token,
            is_half_open_probe,
        })
    }

    /// Updates the tracked lifecycle stage for a reserved permit (e.g. `PreSend`, `MidStream`).
    pub fn record_stage(&self, permit_id: &str, stage: EgressStage) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = inner.reservations.get_mut(permit_id) {
            rec.stage = stage;
        }
    }

    /// Performs the serialized pre-send barrier check right before bytes enter the socket.
    ///
    /// Guarantees that once [`Self::confirm_stop`] returns, zero requests pass handoff.
    pub fn authorize_send_handoff(
        &self,
        permit_id: &str,
        expected_generation: u64,
        now_ms: u64,
    ) -> Result<(), EgressError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.stopped {
            if let Some(rec) = inner.reservations.get_mut(permit_id)
                && matches!(rec.status, ReservationStatus::Reserved)
            {
                let reserved = rec.reserved_tokens;
                let root_id = rec.root_task_id.clone();
                let tier = rec.cost_tier;
                let domain = rec.domain.clone();
                let is_probe = rec.is_half_open_probe;
                rec.stage = EgressStage::Cancelled;
                rec.status = ReservationStatus::ReleasedNotSent {
                    reason: "stopped_before_send".to_string(),
                };
                release_slot_locked(&mut inner, &domain, permit_id, is_probe);
                match tier {
                    CostTier::FreePool => inner.free_global_quota.apply_release_not_sent(reserved),
                    CostTier::Paid => inner.paid_global_quota.apply_release_not_sent(reserved),
                }
                if let Some(root) = inner.root_task_quotas.get_mut(&root_id) {
                    root.apply_release_not_sent(reserved);
                }
            }
            return Err(EgressError::Stopped {
                stop_confirmed_at_ms: inner.stop_confirmed_at_ms.unwrap_or(now_ms),
                stage: "pre_send".to_string(),
            });
        }
        if expected_generation != inner.current_generation {
            return Err(EgressError::StaleGeneration {
                permit_id: permit_id.to_string(),
                permit_generation: expected_generation,
                current_generation: inner.current_generation,
            });
        }
        let rec = inner.reservations.get_mut(permit_id).ok_or_else(|| {
            EgressError::UnknownReservation {
                permit_id: permit_id.to_string(),
            }
        })?;
        rec.stage = EgressStage::MidStream;
        match rec.cost_tier {
            CostTier::FreePool => {
                inner.free_route_request_count = inner.free_route_request_count.saturating_add(1);
            }
            CostTier::Paid => {
                inner.paid_route_request_count = inner.paid_route_request_count.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Atomically closes egress BEFORE invoking any storage flush, revokes the active
    /// generation (making old permits non-replayable), cancels active tokens, and enumerates
    /// every in-flight request individually.
    #[must_use]
    pub fn confirm_stop(&self, now_ms: u64) -> StopReport {
        self.confirm_stop_with_flush(now_ms, |_| {})
    }

    /// Same as [`Self::confirm_stop`], executing `flush` strictly AFTER the stop barrier is
    /// atomically closed and published.
    pub fn confirm_stop_with_flush<F>(&self, now_ms: u64, flush: F) -> StopReport
    where
        F: FnOnce(&StopReport),
    {
        let (mut report, tokens_to_cancel) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let stop_ts = inner.stop_confirmed_at_ms.unwrap_or(now_ms);
            let revoked_generation = inner.current_generation;
            let new_generation = if inner.stopped {
                inner.current_generation
            } else {
                inner.stopped = true;
                inner.stop_confirmed_at_ms = Some(stop_ts);
                let next = inner.current_generation.saturating_add(1);
                inner.current_generation = next;
                next
            };

            let mut in_flight = Vec::new();
            for q in inner.queued.values() {
                in_flight.push(InFlightRequestSnapshot {
                    permit_id: q.permit.permit_id.clone(),
                    task_id: q.permit.task_id.clone(),
                    attempt_id: q.permit.attempt_id.clone(),
                    command_id: q.permit.command_id.clone(),
                    generation: q.permit.generation,
                    domain: q.domain.clone(),
                    cost_tier: q.permit.cost_tier,
                    stage: EgressStage::Queued,
                    reserved_tokens: 0,
                    created_at_ms: q.enqueued_at_ms,
                });
            }
            for rec in inner.reservations.values() {
                if rec.stage.is_active() {
                    in_flight.push(InFlightRequestSnapshot {
                        permit_id: rec.permit_id.clone(),
                        task_id: rec.task_id.clone(),
                        attempt_id: rec.attempt_id.clone(),
                        command_id: rec.command_id.clone(),
                        generation: rec.generation,
                        domain: rec.domain.clone(),
                        cost_tier: rec.cost_tier,
                        stage: rec.stage,
                        reserved_tokens: rec.reserved_tokens,
                        created_at_ms: rec.created_at_ms,
                    });
                }
            }
            let tokens: Vec<CancelToken> = inner.cancel_tokens.values().cloned().collect();
            (
                StopReport {
                    stop_confirmed_at_ms: stop_ts,
                    revoked_generation,
                    new_generation,
                    in_flight,
                    storage_flush_invoked_after_close: false,
                },
                tokens,
            )
        };

        // Cancel in-flight cooperative tokens strictly after closing the send barrier.
        for token in tokens_to_cancel {
            token.cancel();
        }

        // Flush hook runs strictly AFTER egress is closed (never blocks closing egress).
        flush(&report);
        report.storage_flush_invoked_after_close = true;
        report
    }

    /// Re-opens egress under a strictly greater generation. Old generations remain
    /// permanently non-replayable and rolling quotas remain intact.
    pub fn resume_after_stop(&self, new_generation: u64) -> Result<(), EgressError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if new_generation <= inner.current_generation {
            return Err(EgressError::InvalidGenerationTransition {
                requested: new_generation,
                current: inner.current_generation,
            });
        }
        inner.current_generation = new_generation;
        inner.stopped = false;
        inner.stop_confirmed_at_ms = None;
        Ok(())
    }

    /// Records a successful response, settles the reservation once, closes any half-open
    /// probe, and reclaims the local concurrency slot.
    pub fn record_response_success(
        &self,
        permit_id: &str,
        actual_tokens: u64,
        receipt_id: impl Into<String>,
        now_ms: u64,
    ) -> Result<SettlementOutcome, EgressError> {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = inner.reservations.get_mut(permit_id) {
                let domain = rec.domain.clone();
                let is_probe = rec.is_half_open_probe;
                rec.stage = EgressStage::Completed;
                release_slot_locked(&mut inner, &domain, permit_id, is_probe);
                let ds = inner.domains.entry(domain).or_default();
                ds.consecutive_502_ms.clear();
                ds.rate_limit_strikes = 0;
                ds.half_open = false;
                ds.open_until_ms = None;
                ds.open_reason = None;
            }
        }
        self.settle_receipt(SettlementReceipt {
            receipt_id: receipt_id.into(),
            permit_id: permit_id.to_string(),
            actual_tokens,
            is_fault: false,
            source: ReceiptSource::ProviderResponse,
            settled_at_ms: now_ms,
        })
    }

    /// Records an HTTP 502 with unknown upstream usage (U01 / L05).
    ///
    /// - Free pool: retains conservative estimate, marks unknown (never auto-replayed),
    ///   reclaims local concurrency slot, records 502 toward domain cooldown.
    /// - Paid pool: holds reservation for reconciliation (never auto-released), marks unknown,
    ///   reclaims local concurrency slot.
    pub fn record_http_502_unknown(&self, permit_id: &str, now_ms: u64) -> Result<(), EgressError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (domain, is_probe, tier, reserved_tokens, root_task_id, should_transition) = {
            let rec = inner.reservations.get_mut(permit_id).ok_or_else(|| {
                EgressError::UnknownReservation {
                    permit_id: permit_id.to_string(),
                }
            })?;
            rec.stage = EgressStage::Unknown;
            let should_tx = matches!(rec.status, ReservationStatus::Reserved);
            if should_tx {
                rec.status = match rec.cost_tier {
                    CostTier::FreePool => ReservationStatus::UnknownConservativeEstimate,
                    CostTier::Paid => ReservationStatus::UnknownHeldForReconciliation,
                };
            }
            (
                rec.domain.clone(),
                rec.is_half_open_probe,
                rec.cost_tier,
                rec.reserved_tokens,
                rec.root_task_id.clone(),
                should_tx,
            )
        };

        if should_transition {
            match tier {
                CostTier::FreePool => inner
                    .free_global_quota
                    .apply_unknown_estimate(reserved_tokens),
                CostTier::Paid => inner
                    .paid_global_quota
                    .apply_unknown_estimate(reserved_tokens),
            }
            if let Some(root) = inner.root_task_quotas.get_mut(&root_task_id) {
                root.apply_unknown_estimate(reserved_tokens);
            }
        }
        inner.unknown_request_ids.insert(permit_id.to_string());
        release_slot_locked(&mut inner, &domain, permit_id, is_probe);

        let window_ms = self.config.cooldown.failure_502_window_ms;
        let threshold = self.config.cooldown.failure_502_threshold as usize;
        let cooldown_ms = self.config.cooldown.failure_502_cooldown_ms;
        let ds = inner.domains.entry(domain).or_default();
        if is_probe {
            ds.half_open = false;
            ds.open_until_ms = Some(now_ms.saturating_add(cooldown_ms));
            ds.open_reason = Some(CooldownReason::Consecutive502);
        } else {
            ds.consecutive_502_ms
                .retain(|ts| now_ms.saturating_sub(*ts) <= window_ms);
            ds.consecutive_502_ms.push(now_ms);
            if ds.consecutive_502_ms.len() >= threshold {
                ds.open_until_ms = Some(now_ms.saturating_add(cooldown_ms));
                ds.open_reason = Some(CooldownReason::Consecutive502);
                ds.half_open = false;
            }
        }
        Ok(())
    }

    /// Records a timeout on an in-flight request (U01).
    ///
    /// Paid reservations are HELD for reconciliation and NEVER auto-released on timeout.
    /// Free reservations retain their conservative estimate until late settlement.
    pub fn record_timeout(&self, permit_id: &str, now_ms: u64) -> Result<(), EgressError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (domain, is_probe, tier, reserved_tokens, root_task_id, should_transition) = {
            let rec = inner.reservations.get_mut(permit_id).ok_or_else(|| {
                EgressError::UnknownReservation {
                    permit_id: permit_id.to_string(),
                }
            })?;
            rec.stage = EgressStage::Unknown;
            let should_tx = matches!(rec.status, ReservationStatus::Reserved);
            if should_tx {
                rec.status = match rec.cost_tier {
                    CostTier::FreePool => ReservationStatus::UnknownConservativeEstimate,
                    CostTier::Paid => ReservationStatus::UnknownHeldForReconciliation,
                };
            }
            (
                rec.domain.clone(),
                rec.is_half_open_probe,
                rec.cost_tier,
                rec.reserved_tokens,
                rec.root_task_id.clone(),
                should_tx,
            )
        };
        if should_transition {
            match tier {
                CostTier::FreePool => inner
                    .free_global_quota
                    .apply_unknown_estimate(reserved_tokens),
                CostTier::Paid => inner
                    .paid_global_quota
                    .apply_unknown_estimate(reserved_tokens),
            }
            if let Some(root) = inner.root_task_quotas.get_mut(&root_task_id) {
                root.apply_unknown_estimate(reserved_tokens);
            }
        }
        inner.unknown_request_ids.insert(permit_id.to_string());
        release_slot_locked(&mut inner, &domain, permit_id, is_probe);
        let _ = now_ms;
        Ok(())
    }

    /// Explicitly refuses timeout-based auto-release for paid or unknown reservations (U01).
    pub fn attempt_timeout_release(&self, permit_id: &str) -> Result<(), EgressError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rec =
            inner
                .reservations
                .get(permit_id)
                .ok_or_else(|| EgressError::UnknownReservation {
                    permit_id: permit_id.to_string(),
                })?;
        match rec.cost_tier {
            CostTier::Paid => Err(EgressError::AutoReleaseForbidden {
                permit_id: permit_id.to_string(),
            }),
            CostTier::FreePool => match rec.status {
                ReservationStatus::UnknownConservativeEstimate
                | ReservationStatus::UnknownHeldForReconciliation => {
                    Err(EgressError::AutoReleaseForbidden {
                        permit_id: permit_id.to_string(),
                    })
                }
                _ => Ok(()),
            },
        }
    }

    /// Records an HTTP 429 response, freezing the quota domain honoring `Retry-After`
    /// without shortening server-mandated wait times (§6.4.2, U07).
    pub fn record_http_429(
        &self,
        permit_id: &str,
        retry_after_header: Option<&str>,
        traffic_class: TrafficClass,
        now_ms: u64,
    ) -> Result<EgressError, EgressError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (domain, is_probe, project_id, model_id, reserved_tokens, root_task_id, tier, tx) = {
            let rec = inner.reservations.get_mut(permit_id).ok_or_else(|| {
                EgressError::UnknownReservation {
                    permit_id: permit_id.to_string(),
                }
            })?;
            rec.stage = EgressStage::Completed;
            let tx = matches!(rec.status, ReservationStatus::Reserved);
            if tx {
                rec.status = ReservationStatus::ReleasedNotSent {
                    reason: "http_429_rejected_by_provider".to_string(),
                };
            }
            (
                rec.domain.clone(),
                rec.is_half_open_probe,
                rec.project_id.clone(),
                rec.model_id.clone(),
                rec.reserved_tokens,
                rec.root_task_id.clone(),
                rec.cost_tier,
                tx,
            )
        };
        if tx {
            match tier {
                CostTier::FreePool => inner
                    .free_global_quota
                    .apply_release_not_sent(reserved_tokens),
                CostTier::Paid => inner
                    .paid_global_quota
                    .apply_release_not_sent(reserved_tokens),
            }
            if let Some(root) = inner.root_task_quotas.get_mut(&root_task_id) {
                root.apply_release_not_sent(reserved_tokens);
            }
        }
        release_slot_locked(&mut inner, &domain, permit_id, is_probe);

        let now_sys = UNIX_EPOCH + Duration::from_millis(now_ms);
        let server_retry_after_ms = retry_after_header
            .and_then(|v| parse_retry_after_at(v, now_sys))
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));

        let init_ms = self.config.cooldown.rate_limit_initial_backoff_ms;
        let max_ms = self.config.cooldown.rate_limit_max_backoff_ms;
        let ds = inner.domains.entry(domain.clone()).or_default();
        let shift = ds.rate_limit_strikes.min(16);
        let exp_backoff = init_ms.saturating_mul(1_u64 << shift).min(max_ms);
        ds.rate_limit_strikes = ds.rate_limit_strikes.saturating_add(1);
        // Never shorten server-supplied Retry-After.
        let retry_after_ms = server_retry_after_ms.unwrap_or(exp_backoff);
        let retry_until_ms = now_ms.saturating_add(retry_after_ms);
        ds.open_until_ms = Some(retry_until_ms);
        ds.open_reason = Some(CooldownReason::RateLimited429);
        ds.half_open = false;

        let is_locked = matches!(
            inner
                .project_model_policies
                .get(&project_id)
                .unwrap_or(&self.config.default_model_policy),
            ModelLockPolicy::Locked(m) if *m == model_id
        );
        if is_locked {
            let action = match traffic_class {
                TrafficClass::Foreground => LockedModelAction::ImmediateError,
                TrafficClass::Background => LockedModelAction::BackgroundCooldown {
                    retry_until_ms,
                    retry_after_ms,
                },
            };
            Ok(EgressError::LockedModelUnavailable {
                model_id,
                traffic_class,
                action,
            })
        } else {
            Ok(EgressError::DomainCoolingDown {
                domain,
                retry_until_ms,
                half_open_busy: false,
            })
        }
    }

    /// Reconciles a reserved or unknown-usage entry idempotently.
    ///
    /// Duplicate receipts leave balances completely unchanged.
    pub fn settle_receipt(
        &self,
        receipt: SettlementReceipt,
    ) -> Result<SettlementOutcome, EgressError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = inner.settled_receipts.get(&receipt.permit_id) {
            if existing.receipt_id == receipt.receipt_id
                && existing.actual_tokens == receipt.actual_tokens
            {
                return Ok(SettlementOutcome::DuplicateNoop {
                    permit_id: receipt.permit_id,
                    receipt_id: receipt.receipt_id,
                });
            }
            return Ok(SettlementOutcome::ConflictIgnored {
                permit_id: receipt.permit_id,
                receipt_id: receipt.receipt_id,
                existing_actual_tokens: existing.actual_tokens,
                incoming_actual_tokens: receipt.actual_tokens,
            });
        }

        let (from_unknown, held_tokens, root_task_id, tier) = {
            let rec = inner.reservations.get(&receipt.permit_id).ok_or_else(|| {
                EgressError::UnknownReservation {
                    permit_id: receipt.permit_id.clone(),
                }
            })?;
            let from_unknown = match rec.status {
                ReservationStatus::Reserved => false,
                ReservationStatus::UnknownConservativeEstimate
                | ReservationStatus::UnknownHeldForReconciliation => true,
                ReservationStatus::Settled {
                    actual_tokens,
                    ref receipt_id,
                    ..
                } => {
                    if *receipt_id == receipt.receipt_id && actual_tokens == receipt.actual_tokens {
                        return Ok(SettlementOutcome::DuplicateNoop {
                            permit_id: receipt.permit_id,
                            receipt_id: receipt.receipt_id,
                        });
                    }
                    return Ok(SettlementOutcome::ConflictIgnored {
                        permit_id: receipt.permit_id,
                        receipt_id: receipt.receipt_id,
                        existing_actual_tokens: actual_tokens,
                        incoming_actual_tokens: receipt.actual_tokens,
                    });
                }
                ReservationStatus::ReleasedNotSent { .. } => {
                    return Ok(SettlementOutcome::DuplicateNoop {
                        permit_id: receipt.permit_id,
                        receipt_id: receipt.receipt_id,
                    });
                }
            };
            (
                from_unknown,
                rec.reserved_tokens,
                rec.root_task_id.clone(),
                rec.cost_tier,
            )
        };

        let refunded_tokens = held_tokens.saturating_sub(receipt.actual_tokens);
        match tier {
            CostTier::FreePool => inner.free_global_quota.apply_settlement(
                from_unknown,
                held_tokens,
                receipt.actual_tokens,
                receipt.is_fault,
            ),
            CostTier::Paid => inner.paid_global_quota.apply_settlement(
                from_unknown,
                held_tokens,
                receipt.actual_tokens,
                receipt.is_fault,
            ),
        }
        if let Some(root) = inner.root_task_quotas.get_mut(&root_task_id) {
            root.apply_settlement(
                from_unknown,
                held_tokens,
                receipt.actual_tokens,
                receipt.is_fault,
            );
        }

        if let Some(rec) = inner.reservations.get_mut(&receipt.permit_id) {
            rec.status = ReservationStatus::Settled {
                actual_tokens: receipt.actual_tokens,
                refunded_tokens,
                is_fault: receipt.is_fault,
                source: receipt.source,
                receipt_id: receipt.receipt_id.clone(),
            };
        }
        inner
            .settled_receipts
            .insert(receipt.permit_id.clone(), receipt.clone());

        Ok(SettlementOutcome::Settled {
            permit_id: receipt.permit_id,
            previous_held_tokens: held_tokens,
            actual_tokens: receipt.actual_tokens,
            refunded_tokens,
        })
    }

    /// Checks whether a request ID and generation may be replayed.
    pub fn check_replay_allowed(
        &self,
        request_id: &str,
        generation: u64,
    ) -> Result<(), EgressError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.unknown_request_ids.contains(request_id) {
            return Err(EgressError::UnknownRequestReplayBlocked {
                request_id: request_id.to_string(),
            });
        }
        if generation != inner.current_generation {
            return Err(EgressError::StaleGeneration {
                permit_id: request_id.to_string(),
                permit_generation: generation,
                current_generation: inner.current_generation,
            });
        }
        Ok(())
    }

    /// Executes an authorized HTTP/1.1 POST through the controlled egress gate using ONLY
    /// the isolated sender matching `permit.cost_tier`.
    pub async fn execute_http_request(
        &self,
        permit: Option<EgressPermit>,
        target_url: &str,
        traffic_class: TrafficClass,
        body: Vec<u8>,
        extra_headers: BTreeMap<String, String>,
        now_ms: u64,
    ) -> Result<EgressHttpResponse, EgressError> {
        let parsed = Url::parse(target_url)
            .map_err(|e| EgressError::Transport(format!("invalid target_url: {e}")))?;
        if parsed.scheme() != "http" {
            return Err(EgressError::Transport(format!(
                "controlled_egress loopback transport requires http scheme, got '{}'",
                parsed.scheme()
            )));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| EgressError::Transport("target_url missing host".to_string()))?;
        let port = parsed.port().unwrap_or(80);
        let authority = format!("{host}:{port}");

        let handle = self.reserve(permit, &authority, traffic_class, now_ms)?;
        let permit_id = handle.permit.permit_id.clone();

        // Build headers strictly through the isolated sender for this cost tier.
        let mut headers = http::HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            HOST,
            HeaderValue::from_str(&authority)
                .map_err(|e| EgressError::Transport(format!("invalid host header: {e}")))?,
        );
        insert_audit_header(&mut headers, HEADER_PERMIT_ID, &handle.permit.permit_id)?;
        insert_audit_header(&mut headers, HEADER_TASK_ID, &handle.permit.task_id)?;
        insert_audit_header(&mut headers, HEADER_ATTEMPT_ID, &handle.permit.attempt_id)?;
        insert_audit_header(&mut headers, HEADER_COMMAND_ID, &handle.permit.command_id)?;
        insert_audit_header(
            &mut headers,
            HEADER_GENERATION,
            &handle.permit.generation.to_string(),
        )?;
        insert_audit_header(&mut headers, HEADER_PROJECT_ID, &handle.permit.project_id)?;
        insert_audit_header(&mut headers, HEADER_MODEL_ID, &handle.permit.model_id)?;
        insert_audit_header(
            &mut headers,
            HEADER_COST_TIER,
            handle.permit.cost_tier.as_str(),
        )?;
        insert_audit_header(&mut headers, HEADER_PURPOSE, handle.permit.purpose.as_str())?;

        match handle.permit.cost_tier {
            CostTier::FreePool => {
                if let Err(err) = self.free_sender.apply_headers(&mut headers, &extra_headers) {
                    self.release_before_send(&permit_id, "credential_isolation_rejected");
                    return Err(err);
                }
            }
            CostTier::Paid => {
                if let Some(ref paid) = self.paid_sender_token {
                    let hv = HeaderValue::from_str(&paid.bearer_header_value()).map_err(|e| {
                        EgressError::CredentialIsolationViolation {
                            reason: format!("invalid paid header: {e}"),
                        }
                    })?;
                    headers.insert(AUTHORIZATION, hv);
                }
            }
        }

        self.record_stage(&permit_id, EgressStage::PreSend);

        // Serialize final handoff so stop barrier closes deterministically before TCP write.
        let _handoff_guard = self.handoff_lock.lock().await;
        let sent_at_ms = now_unix_ms();
        self.authorize_send_handoff(&permit_id, handle.permit.generation, sent_at_ms)?;

        let path = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_string(),
        };
        let mut req_builder = Request::builder().method(Method::POST).uri(path);
        if let Some(hdrs) = req_builder.headers_mut() {
            *hdrs = headers;
        }
        let req = req_builder
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| EgressError::Transport(format!("failed to build request: {e}")))?;

        let stream = match TcpStream::connect(&authority).await {
            Ok(s) => s,
            Err(e) => {
                self.release_before_send(&permit_id, "connect_failed");
                return Err(EgressError::Transport(format!("connect failed: {e}")));
            }
        };
        let io = TokioIo::new(stream);
        let (mut sender, conn) = match client_http1::handshake(io).await {
            Ok(pair) => pair,
            Err(e) => {
                let _ = self.record_timeout(&permit_id, now_unix_ms());
                return Err(EgressError::Transport(format!("handshake failed: {e}")));
            }
        };
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let resp_fut = sender.send_request(req);
        let resp = tokio::select! {
            _ = handle.cancel_token.cancelled() => {
                let _ = self.record_timeout(&permit_id, now_unix_ms());
                return Err(EgressError::Stopped {
                    stop_confirmed_at_ms: self.stop_confirmed_at_ms().unwrap_or(sent_at_ms),
                    stage: "mid_stream".to_string(),
                });
            }
            res = resp_fut => res.map_err(|e| {
                let _ = self.record_timeout(&permit_id, now_unix_ms());
                EgressError::Transport(format!("send failed: {e}"))
            })?,
        };

        let status = resp.status().as_u16();
        let mut resp_headers = BTreeMap::new();
        for (k, v) in resp.headers() {
            if let Ok(vs) = v.to_str() {
                resp_headers.insert(k.as_str().to_ascii_lowercase(), vs.to_string());
            }
        }
        let body_bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| {
                let _ = self.record_timeout(&permit_id, now_unix_ms());
                EgressError::Transport(format!("body read failed: {e}"))
            })?
            .to_bytes();
        let body_str = String::from_utf8_lossy(&body_bytes).into_owned();

        if status == 502 {
            let _ = self.record_http_502_unknown(&permit_id, now_ms);
        } else if status == 429 {
            let ra = resp_headers.get("retry-after").map(String::as_str);
            let err = self.record_http_429(&permit_id, ra, traffic_class, now_ms)?;
            return Err(err);
        } else if (200..300).contains(&status) {
            let actual = extract_total_tokens(&body_str).unwrap_or(handle.permit.max_tokens);
            let receipt_id = format!("rcpt-{permit_id}");
            let _ = self.record_response_success(&permit_id, actual, receipt_id, now_ms);
        } else {
            let _ = self.record_timeout(&permit_id, now_ms);
        }

        Ok(EgressHttpResponse {
            status,
            headers: resp_headers,
            body: body_str,
            sent_at_ms,
            permit_id,
        })
    }

    fn release_before_send(&self, permit_id: &str, reason: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let info = inner.reservations.get_mut(permit_id).and_then(|rec| {
            if matches!(rec.status, ReservationStatus::Reserved) {
                rec.stage = EgressStage::Cancelled;
                rec.status = ReservationStatus::ReleasedNotSent {
                    reason: reason.to_string(),
                };
                Some((
                    rec.domain.clone(),
                    rec.is_half_open_probe,
                    rec.cost_tier,
                    rec.reserved_tokens,
                    rec.root_task_id.clone(),
                ))
            } else {
                None
            }
        });
        if let Some((domain, is_probe, tier, reserved, root_id)) = info {
            release_slot_locked(&mut inner, &domain, permit_id, is_probe);
            match tier {
                CostTier::FreePool => inner.free_global_quota.apply_release_not_sent(reserved),
                CostTier::Paid => inner.paid_global_quota.apply_release_not_sent(reserved),
            }
            if let Some(root) = inner.root_task_quotas.get_mut(&root_id) {
                root.apply_release_not_sent(reserved);
            }
        }
    }

    /// Returns the recorded stop confirmation timestamp, if stopped.
    #[must_use]
    pub fn stop_confirmed_at_ms(&self) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_confirmed_at_ms
    }

    /// Returns the observable health state of `domain` at `now_ms`.
    #[must_use]
    pub fn domain_health(&self, domain: &str, now_ms: u64) -> DomainHealthSnapshot {
        let norm = normalize_domain(domain);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.domains.entry(norm).or_default().snapshot(now_ms)
    }

    /// Returns a snapshot of the global free-pool quota state.
    #[must_use]
    pub fn free_global_quota(&self) -> PoolQuotaState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free_global_quota
            .clone()
    }

    /// Returns a snapshot of the global paid-pool quota state.
    #[must_use]
    pub fn paid_global_quota(&self) -> PoolQuotaState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .paid_global_quota
            .clone()
    }

    /// Returns the root-task quota state associated with `task_id` (if registered).
    #[must_use]
    pub fn root_task_quota(&self, task_id: &str) -> Option<PoolQuotaState> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let root = inner
            .task_roots
            .get(task_id)
            .map_or(task_id, String::as_str);
        inner.root_task_quotas.get(root).cloned()
    }

    /// Returns the active concurrency count currently held for `domain`.
    #[must_use]
    pub fn active_concurrency(&self, domain: &str) -> usize {
        let norm = normalize_domain(domain);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .domains
            .get(&norm)
            .map_or(0, |d| d.active_permits.len())
    }

    /// Returns total requests dispatched over the paid route.
    #[must_use]
    pub fn paid_route_request_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .paid_route_request_count
    }

    /// Returns total requests dispatched over the free route.
    #[must_use]
    pub fn free_route_request_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free_route_request_count
    }

    /// Returns the reservation audit record for `permit_id`, if present.
    #[must_use]
    pub fn reservation(&self, permit_id: &str) -> Option<ReservationRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reservations
            .get(permit_id)
            .cloned()
    }
}

fn release_slot_locked(inner: &mut GateInner, domain: &str, permit_id: &str, is_probe: bool) {
    if let Some(ds) = inner.domains.get_mut(domain) {
        ds.active_permits.remove(permit_id);
        if is_probe && ds.active_probe_permit_id.as_deref() == Some(permit_id) {
            ds.active_probe_permit_id = None;
        }
    }
}

fn normalize_domain(domain: &str) -> String {
    domain.trim().to_ascii_lowercase()
}

fn insert_audit_header(
    headers: &mut http::HeaderMap,
    name: &'static str,
    value: &str,
) -> Result<(), EgressError> {
    let hv = HeaderValue::from_str(value).map_err(|e| EgressError::InvalidPermit {
        reason: format!("header '{name}': {e}"),
    })?;
    headers.insert(HeaderName::from_static(name), hv);
    Ok(())
}

fn extract_total_tokens(body: &str) -> Option<u64> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    val.get("usage")
        .and_then(|u| u.get("total_tokens"))
        .and_then(serde_json::Value::as_u64)
}

/// Request record captured by [`CountableFakeEndpoint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RecordedRequest {
    pub seq: u64,
    pub received_at_ms: u64,
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub purpose: Option<String>,
    pub permit_id: Option<String>,
    pub model_id: Option<String>,
    pub cost_tier: Option<String>,
    pub body: String,
}

/// Canned HTTP response specification for [`CountableFakeEndpoint::start_scripted`].
#[derive(Debug, Clone)]
pub struct FakeResponseSpec {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl FakeResponseSpec {
    /// Returns a 200 OK JSON response with `usage.total_tokens`.
    #[must_use]
    pub fn ok_usage(total_tokens: u64) -> Self {
        Self {
            status: 200,
            headers: BTreeMap::from([("content-type".to_string(), "application/json".to_string())]),
            body: serde_json::json!({
                "ok": true,
                "usage": { "total_tokens": total_tokens }
            })
            .to_string(),
        }
    }

    /// Returns a 502 Bad Gateway response with no usage field.
    #[must_use]
    pub fn bad_gateway_unknown() -> Self {
        Self {
            status: 502,
            headers: BTreeMap::from([("content-type".to_string(), "application/json".to_string())]),
            body: serde_json::json!({ "error": "upstream_bad_gateway" }).to_string(),
        }
    }

    /// Returns a 429 Too Many Requests response with an explicit `Retry-After` header.
    #[must_use]
    pub fn rate_limited(retry_after_secs: u64) -> Self {
        Self {
            status: 429,
            headers: BTreeMap::from([
                ("content-type".to_string(), "application/json".to_string()),
                ("retry-after".to_string(), retry_after_secs.to_string()),
            ]),
            body: serde_json::json!({ "error": "rate_limited" }).to_string(),
        }
    }
}

/// Real loopback HTTP/1.1 endpoint backed by `tokio::net::TcpListener` for counting outbound
/// requests, auditing timestamps, inspecting headers for zero paid-credential leakage, and
/// detecting unexpected planning/routing calls (L07).
#[derive(Debug)]
pub struct CountableFakeEndpoint {
    addr: SocketAddr,
    url: String,
    records: Arc<Mutex<Vec<RecordedRequest>>>,
    stop_flag: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl CountableFakeEndpoint {
    /// Starts a loopback endpoint using a custom response closure.
    pub async fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> FakeResponseSpec + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind CountableFakeEndpoint loopback");
        let addr = listener.local_addr().expect("local addr");
        let url = format!("http://{addr}/v1/chat/completions");
        let records = Arc::new(Mutex::new(Vec::new()));
        let seq_counter = Arc::new(AtomicU64::new(1));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);

        let rec_clone = Arc::clone(&records);
        let seq_clone = Arc::clone(&seq_counter);
        let stop_clone = Arc::clone(&stop_flag);

        let task = tokio::spawn(async move {
            while !stop_clone.load(Ordering::Acquire) {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let rec_inner = Arc::clone(&rec_clone);
                let seq_inner = Arc::clone(&seq_clone);
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let rec_svc = Arc::clone(&rec_inner);
                        let seq_svc = Arc::clone(&seq_inner);
                        let h_svc = Arc::clone(&h);
                        async move {
                            let method = req.method().as_str().to_string();
                            let path = req
                                .uri()
                                .path_and_query()
                                .map_or("/", |pq| pq.as_str())
                                .to_string();
                            let mut headers = BTreeMap::new();
                            for (k, v) in req.headers() {
                                if let Ok(vs) = v.to_str() {
                                    headers.insert(k.as_str().to_ascii_lowercase(), vs.to_string());
                                }
                            }
                            let body_bytes = req
                                .into_body()
                                .collect()
                                .await
                                .map(|c| c.to_bytes())
                                .unwrap_or_default();
                            let body = String::from_utf8_lossy(&body_bytes).into_owned();
                            let record = RecordedRequest {
                                seq: seq_svc.fetch_add(1, Ordering::AcqRel),
                                received_at_ms: now_unix_ms(),
                                method,
                                path,
                                purpose: headers.get(HEADER_PURPOSE).cloned(),
                                permit_id: headers.get(HEADER_PERMIT_ID).cloned(),
                                model_id: headers.get(HEADER_MODEL_ID).cloned(),
                                cost_tier: headers.get(HEADER_COST_TIER).cloned(),
                                headers,
                                body,
                            };
                            let spec = h_svc(&record);
                            rec_svc
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(record);

                            let status =
                                StatusCode::from_u16(spec.status).unwrap_or(StatusCode::OK);
                            let mut builder = Response::builder().status(status);
                            if let Some(rh) = builder.headers_mut() {
                                for (k, v) in spec.headers {
                                    if let (Ok(hn), Ok(hv)) = (
                                        HeaderName::from_bytes(k.as_bytes()),
                                        HeaderValue::from_str(&v),
                                    ) {
                                        rh.insert(hn, hv);
                                    }
                                }
                            }
                            let resp = builder
                                .body(Full::new(Bytes::from(spec.body)))
                                .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())));
                            Ok::<_, Infallible>(resp)
                        }
                    });
                    let _ = server_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        Self {
            addr,
            url,
            records,
            stop_flag,
            task,
        }
    }

    /// Starts a loopback endpoint that returns scripted responses in arrival order.
    pub async fn start_scripted(responses: Vec<FakeResponseSpec>) -> Self {
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));
        Self::start(move |_| {
            queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .unwrap_or_else(|| FakeResponseSpec::ok_usage(1))
        })
        .await
    }

    /// Returns the full loopback HTTP URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns the `host:port` authority used for domain allow-listing.
    #[must_use]
    pub fn authority(&self) -> String {
        self.addr.to_string()
    }

    /// Returns total requests received.
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.records.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns a cloned snapshot of all recorded requests.
    #[must_use]
    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Counts requests where any header value contains `needle` (case-sensitive).
    #[must_use]
    pub fn count_requests_with_header_value_containing(&self, needle: &str) -> usize {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| r.headers.values().any(|v| v.contains(needle)))
            .count()
    }

    /// Counts requests containing the specified header name (case-insensitive).
    #[must_use]
    pub fn count_requests_with_header(&self, header_name: &str) -> usize {
        let lower = header_name.to_ascii_lowercase();
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| r.headers.contains_key(&lower))
            .count()
    }

    /// Counts requests whose `x-axon-purpose` matches `purpose`.
    #[must_use]
    pub fn count_requests_by_purpose(&self, purpose: &str) -> usize {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| r.purpose.as_deref() == Some(purpose))
            .count()
    }

    /// Detects unexpected planning or routing calls beyond `expected_max` (L07).
    #[must_use]
    pub fn detect_extra_planning_calls(&self, expected_max: usize) -> Vec<RecordedRequest> {
        let planning: Vec<RecordedRequest> = self
            .records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| matches!(r.purpose.as_deref(), Some("planning") | Some("routing")))
            .cloned()
            .collect();
        if planning.len() > expected_max {
            planning.into_iter().skip(expected_max).collect()
        } else {
            Vec::new()
        }
    }

    /// Returns all requests whose `received_at_ms` is strictly greater than `timestamp_ms`.
    #[must_use]
    pub fn requests_received_after(&self, timestamp_ms: u64) -> Vec<RecordedRequest> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| r.received_at_ms > timestamp_ms)
            .cloned()
            .collect()
    }

    /// Stops accepting new connections and aborts the listener task.
    pub fn shutdown(self) {
        self.stop_flag.store(true, Ordering::Release);
        self.task.abort();
    }
}
