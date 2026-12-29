//! Synoe v1 cross-repo envelope contract, guardrails, managed dispatcher, and schema digest helpers.
//!
//! # Module Governance (§20.3)
//! - **Responsibility**: Defines [`SynoeEnvelopeV1`], [`ControlledContentRef`],
//!   [`SynoeMessageCategory`], [`StopReceiptPayload`], [`SynoeAuthorizationGrant`],
//!   [`SynoeManagedDispatcher`], deterministic wire validation (version, generation, full
//!   6,144 UTF-8 byte envelope limit at §14.6 stage entry, depth, unknown/high-risk fields,
//!   managed `kind` classification, `schema_digest`, `contract_version`, and `content_ref`
//!   checks), protected non-truncation preparation, [`CommandIdempotencyGuard`],
//!   [`GenerationGuard`], control-state transition validation, and the standalone Draft 2020-12
//!   `schema-v1.json` LF-normalized SHA-256 digest.
//! - **Authorization boundary**: [`SynoeEnvelopeV1::from_json_checked`] and
//!   [`SynoeEnvelopeV1::validate`] check wire legality ONLY and **NEVER** grant execution
//!   authorization. Fixtures never grant permissions. Callers must pass an explicit
//!   [`SynoeAuthorizationGrant`] to [`SynoeManagedDispatcher::dispatch_json`].
//! - **Single owner**: `crates/axon-protocol` (`synoe_v1`).
//! - **Allowed callers**: `axon-session`, `axon-gateway`, `soma-core`, `soma-desktop`, and
//!   cross-repo contract test harnesses.
//! - **Failure modes**: Version mismatch, incompatible semver contract version, non-positive or
//!   stale generation, full serialized UTF-8 envelope exceeding 6,144 bytes (§14.6), JSON depth
//!   exceeding 16, non-object payload, unknown top-level fields, unsupported message kinds,
//!   forbidden high-risk fields anywhere in envelope or payload, schema digest mismatch,
//!   missing/unauthorized grant or identity mismatch, expired/cross-project/arbitrary-path content
//!   references (U03), illegal control-state transitions, protected-field truncation attempts,
//!   and duplicate or conflicting replays.
//! - **Recovery command**: `cargo test -p axon-protocol --locked --offline --test synoe_v1_contract`
//! - **Tests**: `crates/axon-protocol/tests/synoe_v1_contract.rs` and
//!   `crates/axon-protocol/fixtures/synoe_v1/*.json`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::encoding::sha256_hex;
use crate::version::ProtocolVersion;

/// Integer wire protocol version required for all Synoe v1 envelopes.
pub const SYNOE_PROTOCOL_VERSION_V1: u32 = 1;

/// Maximum serialized UTF-8 byte length for a full Synoe v1 wire envelope at stage entry (§14.6).
pub const SYNOE_MAX_ENVELOPE_BYTES: usize = 6_144;

/// Maximum UTF-8 serialized byte limit for Synoe v1 stage entry points (§14.6).
///
/// The metered object is the **full serialized UTF-8 wire envelope JSON bytes** at stage entry,
/// aligned with §14.6 (not only the inner `payload` object).
pub const SYNOE_MAX_PAYLOAD_BYTES: usize = SYNOE_MAX_ENVELOPE_BYTES;

/// Maximum allowed JSON nesting depth for a v1 envelope (root object = depth 1).
pub const SYNOE_MAX_JSON_DEPTH: usize = 16;

/// Canonical schema identifier string for Synoe v1 envelopes.
pub const SYNOE_V1_SCHEMA_ID: &str = "synoe.envelope.v1";

/// Standalone JSON Schema Draft 2020-12 definition for Synoe v1 managed wire envelopes.
pub const SYNOE_V1_SCHEMA_JSON: &str = include_str!("../fixtures/synoe_v1/schema-v1.json");

/// Payload keys that MUST NEVER be trimmed or dropped to fit within [`SYNOE_MAX_ENVELOPE_BYTES`].
pub const PROTECTED_PAYLOAD_KEYS: &[&str] = &[
    "permissions",
    "write_boundaries",
    "acceptance_constraints",
    "authorization",
    "policy_version",
    "required_checks",
    "owned_files",
];

/// High-risk field names forbidden anywhere in a Synoe v1 envelope or payload.
pub const HIGH_RISK_FIELDS: &[&str] = &[
    "bypass_budget",
    "force_paid",
    "skip_verify",
    "override_policy",
    "raw_credentials",
    "allow_untrusted_merge",
    "unsafe_exec",
    "arbitrary_file_path",
];

const ALLOWED_TOP_LEVEL_FIELDS: &[&str] = &[
    "protocol_version",
    "project_id",
    "session_id",
    "goal_id",
    "run_id",
    "task_id",
    "attempt_id",
    "command_id",
    "generation",
    "kind",
    "payload",
    "schema_digest",
    "contract_version",
    "policy_version",
    "emitted_at_ms",
    "content_ref",
];

/// Returns the lowercase 64-character SHA-256 hex digest of the LF-normalized
/// [`SYNOE_V1_SCHEMA_JSON`] bytes (invariant under Windows CRLF checkouts).
#[must_use]
pub fn synoe_v1_schema_digest() -> String {
    let normalized = SYNOE_V1_SCHEMA_JSON.replace("\r\n", "\n");
    sha256_hex(normalized.as_bytes())
}

/// Top-level message categories recognized in the Synoe v1 managed vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SynoeMessageCategory {
    Stop,
    Control,
    Receipt,
    Event,
    Evidence,
    Routing,
    Edit,
}

/// Classifies a managed message `kind` against the governed Synoe v1 vocabulary.
///
/// Supported forms: `stop`, `stop_receipt`, `task_control`, `control.*`, `receipt.*`,
/// `event.*`, `evidence.*`, `routing.*`, and `edit.*`.
pub fn classify_managed_kind(kind: &str) -> Result<SynoeMessageCategory, SynoeV1Error> {
    match kind {
        "stop" => Ok(SynoeMessageCategory::Stop),
        "stop_receipt" => Ok(SynoeMessageCategory::Receipt),
        "task_control" => Ok(SynoeMessageCategory::Control),
        _ => {
            if let Some((prefix, suffix)) = kind.split_once('.')
                && is_valid_kind_suffix(suffix)
            {
                return match prefix {
                    "control" => Ok(SynoeMessageCategory::Control),
                    "receipt" => Ok(SynoeMessageCategory::Receipt),
                    "event" => Ok(SynoeMessageCategory::Event),
                    "evidence" => Ok(SynoeMessageCategory::Evidence),
                    "routing" => Ok(SynoeMessageCategory::Routing),
                    "edit" => Ok(SynoeMessageCategory::Edit),
                    _ => Err(SynoeV1Error::UnsupportedKind {
                        kind: kind.to_string(),
                    }),
                };
            }
            Err(SynoeV1Error::UnsupportedKind {
                kind: kind.to_string(),
            })
        }
    }
}

/// Negotiates managed wire version (`1` exact integer equality) and semver `contract_version`.
///
/// Delegates semver negotiation to [`ProtocolVersion::negotiate`].
pub fn negotiate_managed_version(
    client_wire: u32,
    server_wire: u32,
    client_contract: &str,
    server_contract: &str,
) -> Result<ProtocolVersion, SynoeV1Error> {
    if client_wire != SYNOE_PROTOCOL_VERSION_V1 {
        return Err(SynoeV1Error::VersionMismatch {
            expected: SYNOE_PROTOCOL_VERSION_V1,
            actual: client_wire.to_string(),
        });
    }
    if server_wire != SYNOE_PROTOCOL_VERSION_V1 {
        return Err(SynoeV1Error::VersionMismatch {
            expected: SYNOE_PROTOCOL_VERSION_V1,
            actual: server_wire.to_string(),
        });
    }

    let client = ProtocolVersion::parse(client_contract).map_err(|err| {
        SynoeV1Error::ContractVersionIncompatible {
            reason: err.to_string(),
        }
    })?;
    let server = ProtocolVersion::parse(server_contract).map_err(|err| {
        SynoeV1Error::ContractVersionIncompatible {
            reason: err.to_string(),
        }
    })?;

    ProtocolVersion::negotiate(client, server).map_err(|err| {
        SynoeV1Error::ContractVersionIncompatible {
            reason: err.to_string(),
        }
    })
}

/// Verification status of a stop receipt, distinguishing local acceptance from trusted
/// executor observation of egress closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReceiptStatus {
    /// Stop command was accepted locally without trusted executor observation of egress closure.
    AcceptedPendingVerification,
    /// Trusted observer confirmed egress closed with one or more in-flight requests still draining.
    EgressClosedPendingInFlight,
    /// Trusted observer confirmed egress closed and zero remaining in-flight requests.
    EgressClosedConfirmed,
}

/// Structured receipt payload for managed `stop` acceptance and observed egress closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct StopReceiptPayload {
    pub original_command_id: String,
    pub generation: u64,
    pub status: StopReceiptStatus,
    pub egress_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_confirmed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_requests: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer_id: Option<String>,
}

impl StopReceiptPayload {
    /// Builds an unconfirmed receipt emitted when a `stop` command is accepted without trusted
    /// executor observation of egress closure.
    #[must_use]
    pub fn accepted_pending_verification(original_command_id: String, generation: u64) -> Self {
        Self {
            original_command_id,
            generation,
            status: StopReceiptStatus::AcceptedPendingVerification,
            egress_closed: false,
            stop_confirmed_at_ms: None,
            in_flight_requests: None,
            observer_id: None,
        }
    }

    /// Validates all stop-receipt invariants against the enclosing `envelope_generation`.
    pub fn validate(&self, envelope_generation: u64) -> Result<(), SynoeV1Error> {
        if self.original_command_id.trim().is_empty() {
            return Err(SynoeV1Error::InvalidReceiptPayload {
                reason: "original_command_id must be non-empty".to_string(),
            });
        }
        if self.generation == 0 {
            return Err(SynoeV1Error::InvalidReceiptPayload {
                reason: "generation must be >= 1".to_string(),
            });
        }
        if self.generation != envelope_generation {
            return Err(SynoeV1Error::InvalidReceiptPayload {
                reason: format!(
                    "receipt generation {} does not match envelope generation {}",
                    self.generation, envelope_generation
                ),
            });
        }

        match self.status {
            StopReceiptStatus::AcceptedPendingVerification => {
                if self.egress_closed {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "accepted_pending_verification requires egress_closed=false"
                            .to_string(),
                    });
                }
                if self.stop_confirmed_at_ms.is_some() {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "accepted_pending_verification forbids stop_confirmed_at_ms"
                            .to_string(),
                    });
                }
                if self.in_flight_requests.is_some() {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "accepted_pending_verification forbids in_flight_requests"
                            .to_string(),
                    });
                }
                if self.observer_id.is_some() {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "accepted_pending_verification forbids observer_id".to_string(),
                    });
                }
            }
            StopReceiptStatus::EgressClosedPendingInFlight => {
                if !self.egress_closed {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "egress_closed_pending_in_flight requires egress_closed=true"
                            .to_string(),
                    });
                }
                if self.stop_confirmed_at_ms.is_none() {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "egress_closed_pending_in_flight requires stop_confirmed_at_ms"
                            .to_string(),
                    });
                }
                match self.observer_id.as_deref() {
                    Some(obs) if !obs.trim().is_empty() => {}
                    _ => {
                        return Err(SynoeV1Error::InvalidReceiptPayload {
                            reason:
                                "egress_closed_pending_in_flight requires non-empty observer_id"
                                    .to_string(),
                        });
                    }
                }
                match self.in_flight_requests.as_deref() {
                    Some(reqs) if !reqs.is_empty() => {
                        if reqs.iter().any(|r| r.trim().is_empty()) {
                            return Err(SynoeV1Error::InvalidReceiptPayload {
                                reason: "in_flight_requests entries must be non-empty".to_string(),
                            });
                        }
                    }
                    _ => {
                        return Err(SynoeV1Error::InvalidReceiptPayload {
                            reason: "egress_closed_pending_in_flight requires non-empty in_flight_requests"
                                .to_string(),
                        });
                    }
                }
            }
            StopReceiptStatus::EgressClosedConfirmed => {
                if !self.egress_closed {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "egress_closed_confirmed requires egress_closed=true".to_string(),
                    });
                }
                if self.stop_confirmed_at_ms.is_none() {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: "egress_closed_confirmed requires stop_confirmed_at_ms".to_string(),
                    });
                }
                match self.observer_id.as_deref() {
                    Some(obs) if !obs.trim().is_empty() => {}
                    _ => {
                        return Err(SynoeV1Error::InvalidReceiptPayload {
                            reason: "egress_closed_confirmed requires non-empty observer_id"
                                .to_string(),
                        });
                    }
                }
                match self.in_flight_requests.as_deref() {
                    Some([]) => {}
                    _ => {
                        return Err(SynoeV1Error::InvalidReceiptPayload {
                            reason: "egress_closed_confirmed requires in_flight_requests=[]"
                                .to_string(),
                        });
                    }
                }
            }
        }

        Ok(())
    }
}

/// Recorded stop command tracked by [`SynoeManagedDispatcher`] for receipt correlation and
/// monotonic lifecycle progression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingStopRecord {
    pub project_id: String,
    pub session_id: String,
    pub goal_id: String,
    pub run_id: Option<String>,
    pub task_id: String,
    pub attempt_id: String,
    pub command_id: String,
    pub generation: u64,
    pub status: StopReceiptStatus,
}

/// Validation context supplied when checking generation monotonicity and content-ref expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynoeValidationContext {
    pub current_generation: u64,
    pub now_ms: u64,
}

impl SynoeValidationContext {
    /// Creates a validation context with the active generation and current epoch time in ms.
    #[must_use]
    pub const fn new(current_generation: u64, now_ms: u64) -> Self {
        Self {
            current_generation,
            now_ms,
        }
    }
}

/// Explicit runtime authorization grant required by [`SynoeManagedDispatcher::dispatch_json`].
///
/// Wire fixtures and schema validation never synthesize or imply a grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct SynoeAuthorizationGrant {
    pub authorized: bool,
    pub project_id: String,
    pub session_id: String,
    pub goal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub task_id: String,
    pub attempt_id: String,
    pub allowed_kinds: Vec<String>,
}

/// Outcome returned by [`SynoeManagedDispatcher::dispatch_json`].
#[derive(Debug, Clone, PartialEq)]
pub enum ManagedDispatchOutcome {
    Accepted {
        envelope: Box<SynoeEnvelopeV1>,
        receipt: Option<StopReceiptPayload>,
    },
    DuplicateNoop {
        command_id: String,
        generation: u64,
    },
}

/// Controlled dispatch gate enforcing wire validation, authorization, identity/scope matching,
/// idempotency, conflicting-replay rejection, stop-receipt correlation, and monotonic generation guards.
#[derive(Debug)]
pub struct SynoeManagedDispatcher {
    generation_guard: GenerationGuard,
    idempotency_guard: CommandIdempotencyGuard,
    pending_stops: BTreeMap<String, PendingStopRecord>,
    side_effect_count: u64,
}

impl SynoeManagedDispatcher {
    /// Creates a new dispatcher starting at `initial_generation` (must be `>= 1`).
    pub fn new(initial_generation: u64) -> Result<Self, SynoeV1Error> {
        Ok(Self {
            generation_guard: GenerationGuard::new(initial_generation)?,
            idempotency_guard: CommandIdempotencyGuard::new(),
            pending_stops: BTreeMap::new(),
            side_effect_count: 0,
        })
    }

    /// Number of accepted commands that produced a logical side effect.
    #[must_use]
    pub const fn side_effect_count(&self) -> u64 {
        self.side_effect_count
    }

    /// Active monotonic generation tracked by this dispatcher.
    #[must_use]
    pub const fn current_generation(&self) -> u64 {
        self.generation_guard.current()
    }

    /// Number of distinct accepted command keys recorded for idempotency.
    #[must_use]
    pub fn accepted_command_count(&self) -> usize {
        self.idempotency_guard.len()
    }

    /// Looks up a previously accepted `stop` command record by its `command_id`.
    #[must_use]
    pub fn pending_stop(&self, command_id: &str) -> Option<&PendingStopRecord> {
        self.pending_stops.get(command_id)
    }

    /// Validates, authorizes, deduplicates, and dispatches a raw JSON envelope.
    ///
    /// Order of checks ensures unauthorized requests, invalid/unmatched/late receipts, and stale
    /// brand-new commands never pollute the idempotency guard or advance the generation counter.
    pub fn dispatch_json(
        &mut self,
        raw_json: &str,
        ctx: SynoeValidationContext,
        grant: Option<&SynoeAuthorizationGrant>,
    ) -> Result<ManagedDispatchOutcome, SynoeV1Error> {
        let env = SynoeEnvelopeV1::from_json_checked(raw_json, ctx)?;

        let Some(grant) = grant else {
            return Err(SynoeV1Error::MissingAuthorization);
        };
        if !grant.authorized {
            return Err(SynoeV1Error::MissingAuthorization);
        }

        verify_identity_field("project_id", &grant.project_id, &env.project_id)?;
        verify_identity_field("session_id", &grant.session_id, &env.session_id)?;
        verify_identity_field("goal_id", &grant.goal_id, &env.goal_id)?;
        if env.run_id != grant.run_id {
            return Err(SynoeV1Error::UnauthorizedIdentity {
                field: "run_id".to_string(),
                expected: grant.run_id.clone().unwrap_or_default(),
                actual: env.run_id.clone().unwrap_or_default(),
            });
        }
        verify_identity_field("task_id", &grant.task_id, &env.task_id)?;
        verify_identity_field("attempt_id", &grant.attempt_id, &env.attempt_id)?;
        if !grant.allowed_kinds.iter().any(|k| k == &env.kind) {
            return Err(SynoeV1Error::UnauthorizedIdentity {
                field: "kind".to_string(),
                expected: grant.allowed_kinds.join(","),
                actual: env.kind.clone(),
            });
        }

        let incoming_digest = env.canonical_digest()?;
        if let Some(existing_digest) = self.idempotency_guard.lookup(&env) {
            if existing_digest == incoming_digest {
                return Ok(ManagedDispatchOutcome::DuplicateNoop {
                    command_id: env.command_id,
                    generation: env.generation,
                });
            }
            return Err(SynoeV1Error::ConflictingReplay {
                command_id: env.command_id,
                existing_digest: existing_digest.to_string(),
                incoming_digest,
            });
        }

        let validated_receipt = if env.kind == "stop_receipt" {
            let receipt = env.parse_stop_receipt_payload()?;
            let Some(stop) = self.pending_stops.get(&receipt.original_command_id) else {
                return Err(SynoeV1Error::UnmatchedStopReceipt {
                    original_command_id: receipt.original_command_id,
                });
            };
            verify_stop_correlation(
                &receipt.original_command_id,
                "project_id",
                &stop.project_id,
                &env.project_id,
            )?;
            verify_stop_correlation(
                &receipt.original_command_id,
                "session_id",
                &stop.session_id,
                &env.session_id,
            )?;
            verify_stop_correlation(
                &receipt.original_command_id,
                "goal_id",
                &stop.goal_id,
                &env.goal_id,
            )?;
            if env.run_id != stop.run_id {
                return Err(SynoeV1Error::StopReceiptCorrelationMismatch {
                    original_command_id: receipt.original_command_id,
                    field: "run_id".to_string(),
                    expected: stop.run_id.clone().unwrap_or_default(),
                    actual: env.run_id.clone().unwrap_or_default(),
                });
            }
            verify_stop_correlation(
                &receipt.original_command_id,
                "task_id",
                &stop.task_id,
                &env.task_id,
            )?;
            verify_stop_correlation(
                &receipt.original_command_id,
                "attempt_id",
                &stop.attempt_id,
                &env.attempt_id,
            )?;
            if receipt.generation != stop.generation {
                return Err(SynoeV1Error::StopReceiptCorrelationMismatch {
                    original_command_id: receipt.original_command_id,
                    field: "generation".to_string(),
                    expected: stop.generation.to_string(),
                    actual: receipt.generation.to_string(),
                });
            }
            if !is_allowed_stop_receipt_progression(stop.status, receipt.status) {
                return Err(SynoeV1Error::LateStopReceipt {
                    original_command_id: receipt.original_command_id,
                    current_status: stop.status,
                    incoming_status: receipt.status,
                });
            }
            Some(receipt)
        } else {
            None
        };

        // Check and advance generation BEFORE recording a brand-new command so stale commands
        // never pollute the idempotency guard.
        self.generation_guard.check_and_advance(env.generation)?;
        self.idempotency_guard.check_and_record(&env)?;
        self.side_effect_count += 1;

        let receipt = if env.kind == "stop" {
            let unconfirmed = StopReceiptPayload::accepted_pending_verification(
                env.command_id.clone(),
                env.generation,
            );
            self.pending_stops.insert(
                env.command_id.clone(),
                PendingStopRecord {
                    project_id: env.project_id.clone(),
                    session_id: env.session_id.clone(),
                    goal_id: env.goal_id.clone(),
                    run_id: env.run_id.clone(),
                    task_id: env.task_id.clone(),
                    attempt_id: env.attempt_id.clone(),
                    command_id: env.command_id.clone(),
                    generation: env.generation,
                    status: unconfirmed.status,
                },
            );
            Some(unconfirmed)
        } else if let Some(receipt) = validated_receipt {
            if let Some(stop) = self.pending_stops.get_mut(&receipt.original_command_id) {
                stop.status = receipt.status;
            }
            Some(receipt)
        } else {
            None
        };

        Ok(ManagedDispatchOutcome::Accepted {
            envelope: Box::new(env),
            receipt,
        })
    }
}

/// Controlled content reference for oversized diffs, context blobs, or contracts (§14.6, U03).
///
/// A digest alone never grants read access; callers must validate project scope, expiry,
/// and opaque reference ID (rejecting arbitrary filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct ControlledContentRef {
    pub ref_id: String,
    pub project_id: String,
    pub purpose: String,
    pub sha256: String,
    pub byte_len: u64,
    pub expires_at_ms: u64,
}

impl ControlledContentRef {
    /// Validates identifier hygiene, SHA-256 format, project scope, and expiration.
    pub fn validate(&self, expected_project_id: &str, now_ms: u64) -> Result<(), SynoeV1Error> {
        require_non_empty("content_ref.ref_id", &self.ref_id)?;
        require_non_empty("content_ref.project_id", &self.project_id)?;
        require_non_empty("content_ref.purpose", &self.purpose)?;

        if is_arbitrary_path(&self.ref_id) {
            return Err(SynoeV1Error::ArbitraryContentRefPath {
                ref_id: self.ref_id.clone(),
            });
        }
        if !is_valid_sha256_hex(&self.sha256) {
            return Err(SynoeV1Error::InvalidContentRefDigest {
                digest: self.sha256.clone(),
            });
        }
        if self.project_id != expected_project_id {
            return Err(SynoeV1Error::CrossProjectContentRef {
                envelope_project: expected_project_id.to_string(),
                ref_project: self.project_id.clone(),
            });
        }
        if self.expires_at_ms <= now_ms {
            return Err(SynoeV1Error::ExpiredContentRef {
                ref_id: self.ref_id.clone(),
                expires_at_ms: self.expires_at_ms,
                now_ms,
            });
        }
        Ok(())
    }
}

/// Canonical Synoe v1 cross-repo envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct SynoeEnvelopeV1 {
    pub protocol_version: u32,
    pub project_id: String,
    pub session_id: String,
    pub goal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub task_id: String,
    pub attempt_id: String,
    pub command_id: String,
    pub generation: u64,
    pub kind: String,
    pub payload: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_ref: Option<ControlledContentRef>,
}

impl SynoeEnvelopeV1 {
    /// Parses a raw JSON string and enforces every Synoe v1 structural and semantic guard.
    ///
    /// **Important**: This method validates **wire legality ONLY** and **NEVER grants execution
    /// authorization**. To enforce authorization grants, identity/scope matching, idempotency,
    /// and replay guards, use [`SynoeManagedDispatcher::dispatch_json`].
    pub fn from_json_checked(
        raw_json: &str,
        ctx: SynoeValidationContext,
    ) -> Result<Self, SynoeV1Error> {
        if raw_json.len() > SYNOE_MAX_ENVELOPE_BYTES {
            return Err(SynoeV1Error::PayloadTooLarge {
                max_bytes: SYNOE_MAX_ENVELOPE_BYTES,
                actual_bytes: raw_json.len(),
            });
        }
        let value: Value =
            serde_json::from_str(raw_json).map_err(|err| SynoeV1Error::InvalidJson {
                reason: err.to_string(),
            })?;
        Self::from_value_checked(value, ctx)
    }

    /// Validates a parsed [`serde_json::Value`] and converts it into [`SynoeEnvelopeV1`].
    ///
    /// Wire legality check only; never grants execution authorization.
    pub fn from_value_checked(
        value: Value,
        ctx: SynoeValidationContext,
    ) -> Result<Self, SynoeV1Error> {
        let obj = value.as_object().ok_or(SynoeV1Error::InvalidEnvelopeType)?;

        // Check depth before traversing deeply nested untrusted input.
        let depth = json_depth(&value);
        if depth > SYNOE_MAX_JSON_DEPTH {
            return Err(SynoeV1Error::JsonDepthExceeded {
                max_depth: SYNOE_MAX_JSON_DEPTH,
                actual_depth: depth,
            });
        }

        // Check high-risk fields anywhere in the envelope before unknown-field checks
        // so forbidden keys always yield a deterministic high-risk rejection.
        if let Some(field) = find_high_risk_field(&value) {
            return Err(SynoeV1Error::ForbiddenHighRiskField { field });
        }

        for key in obj.keys() {
            if !ALLOWED_TOP_LEVEL_FIELDS.contains(&key.as_str()) {
                return Err(SynoeV1Error::UnknownField { field: key.clone() });
            }
        }

        match obj.get("protocol_version") {
            Some(Value::Number(num))
                if num.as_u64() == Some(u64::from(SYNOE_PROTOCOL_VERSION_V1)) => {}
            Some(Value::Number(num)) => {
                return Err(SynoeV1Error::VersionMismatch {
                    expected: SYNOE_PROTOCOL_VERSION_V1,
                    actual: num.to_string(),
                });
            }
            Some(other) => {
                return Err(SynoeV1Error::VersionMismatch {
                    expected: SYNOE_PROTOCOL_VERSION_V1,
                    actual: other.to_string(),
                });
            }
            None => {
                return Err(SynoeV1Error::MissingField {
                    field: "protocol_version".to_string(),
                });
            }
        }

        match obj.get("generation") {
            Some(Value::Number(num)) => match num.as_u64() {
                Some(0) => return Err(SynoeV1Error::InvalidGeneration { generation: 0 }),
                Some(generation) => {
                    if generation < ctx.current_generation {
                        return Err(SynoeV1Error::StaleGeneration {
                            current: ctx.current_generation,
                            actual: generation,
                        });
                    }
                }
                None => {
                    return Err(SynoeV1Error::InvalidJson {
                        reason: format!("generation must be a positive integer, got {num}"),
                    });
                }
            },
            Some(other) => {
                return Err(SynoeV1Error::InvalidJson {
                    reason: format!("generation must be a positive integer, got {other}"),
                });
            }
            None => {
                return Err(SynoeV1Error::MissingField {
                    field: "generation".to_string(),
                });
            }
        }

        match obj.get("payload") {
            Some(Value::Object(_)) => {}
            Some(_) => return Err(SynoeV1Error::NonObjectPayload),
            None => {
                return Err(SynoeV1Error::MissingField {
                    field: "payload".to_string(),
                });
            }
        }

        let envelope: Self =
            serde_json::from_value(value).map_err(|err| SynoeV1Error::InvalidJson {
                reason: err.to_string(),
            })?;
        envelope.validate(ctx)?;
        Ok(envelope)
    }

    /// Validates an already-constructed [`SynoeEnvelopeV1`] against all v1 invariants.
    ///
    /// Checks full serialized UTF-8 envelope bytes (`<= SYNOE_MAX_ENVELOPE_BYTES`),
    /// depth, managed `kind`, `schema_digest`, `contract_version`, high-risk keys, and `content_ref`.
    pub fn validate(&self, ctx: SynoeValidationContext) -> Result<(), SynoeV1Error> {
        if self.protocol_version != SYNOE_PROTOCOL_VERSION_V1 {
            return Err(SynoeV1Error::VersionMismatch {
                expected: SYNOE_PROTOCOL_VERSION_V1,
                actual: self.protocol_version.to_string(),
            });
        }

        require_non_empty("project_id", &self.project_id)?;
        require_non_empty("session_id", &self.session_id)?;
        require_non_empty("goal_id", &self.goal_id)?;
        if let Some(ref run_id) = self.run_id {
            require_non_empty("run_id", run_id)?;
        }
        require_non_empty("task_id", &self.task_id)?;
        require_non_empty("attempt_id", &self.attempt_id)?;
        require_non_empty("command_id", &self.command_id)?;
        require_non_empty("kind", &self.kind)?;
        classify_managed_kind(&self.kind)?;

        if self.generation == 0 {
            return Err(SynoeV1Error::InvalidGeneration { generation: 0 });
        }
        if self.generation < ctx.current_generation {
            return Err(SynoeV1Error::StaleGeneration {
                current: ctx.current_generation,
                actual: self.generation,
            });
        }

        if let Some(ref digest) = self.schema_digest {
            require_non_empty("schema_digest", digest)?;
            if !is_valid_sha256_hex(digest) {
                return Err(SynoeV1Error::InvalidSchemaDigest {
                    digest: digest.clone(),
                });
            }
            let expected = synoe_v1_schema_digest();
            if digest != &expected {
                return Err(SynoeV1Error::SchemaDigestMismatch {
                    expected,
                    actual: digest.clone(),
                });
            }
        }
        if let Some(ref version) = self.contract_version {
            require_non_empty("contract_version", version)?;
            ProtocolVersion::parse(version).map_err(|err| {
                SynoeV1Error::ContractVersionIncompatible {
                    reason: err.to_string(),
                }
            })?;
        }
        if let Some(ref version) = self.policy_version {
            require_non_empty("policy_version", version)?;
        }

        let payload_value = Value::Object(self.payload.clone());
        let payload_depth = json_depth(&payload_value) + 1; // +1 for enclosing envelope object
        if payload_depth > SYNOE_MAX_JSON_DEPTH {
            return Err(SynoeV1Error::JsonDepthExceeded {
                max_depth: SYNOE_MAX_JSON_DEPTH,
                actual_depth: payload_depth,
            });
        }

        if let Some(field) = find_high_risk_field(&payload_value) {
            return Err(SynoeV1Error::ForbiddenHighRiskField { field });
        }

        let envelope_bytes = serde_json::to_vec(self).map_err(|err| SynoeV1Error::InvalidJson {
            reason: err.to_string(),
        })?;
        if envelope_bytes.len() > SYNOE_MAX_ENVELOPE_BYTES {
            return Err(SynoeV1Error::PayloadTooLarge {
                max_bytes: SYNOE_MAX_ENVELOPE_BYTES,
                actual_bytes: envelope_bytes.len(),
            });
        }

        if let Some(ref content_ref) = self.content_ref {
            content_ref.validate(&self.project_id, ctx.now_ms)?;
        }

        if self.kind == "stop_receipt" {
            let _ = self.parse_stop_receipt_payload()?;
        }

        Ok(())
    }

    /// Parses and validates `payload` as a [`StopReceiptPayload`] for `stop_receipt` envelopes.
    pub fn parse_stop_receipt_payload(&self) -> Result<StopReceiptPayload, SynoeV1Error> {
        let receipt: StopReceiptPayload =
            serde_json::from_value(Value::Object(self.payload.clone())).map_err(|err| {
                SynoeV1Error::InvalidReceiptPayload {
                    reason: err.to_string(),
                }
            })?;
        receipt.validate(self.generation)?;
        if receipt.status == StopReceiptStatus::AcceptedPendingVerification {
            for forbidden_key in ["stop_confirmed_at_ms", "in_flight_requests", "observer_id"] {
                if self.payload.contains_key(forbidden_key) {
                    return Err(SynoeV1Error::InvalidReceiptPayload {
                        reason: format!("accepted_pending_verification forbids '{forbidden_key}'"),
                    });
                }
            }
        }
        Ok(receipt)
    }

    /// Prepares an envelope for §14.6 stage entry so its full serialized UTF-8 wire length
    /// fits within [`SYNOE_MAX_ENVELOPE_BYTES`].
    ///
    /// Rejects immediately if `trimmable_excerpt_keys` includes any key from
    /// [`PROTECTED_PAYLOAD_KEYS`]. Only explicitly listed non-essential excerpt keys are trimmed,
    /// along valid UTF-8 char boundaries. Returns [`SynoeV1Error::PayloadTooLarge`] if the envelope
    /// still exceeds 6,144 UTF-8 bytes after exhausting trimmable excerpts.
    pub fn prepare_for_stage_entry(
        &self,
        trimmable_excerpt_keys: &[&str],
    ) -> Result<Self, SynoeV1Error> {
        for &key in trimmable_excerpt_keys {
            if PROTECTED_PAYLOAD_KEYS.contains(&key) {
                return Err(SynoeV1Error::ProtectedFieldTruncationForbidden {
                    field: key.to_string(),
                });
            }
        }

        let mut candidate = self.clone();
        let mut encoded_len = serialized_len(&candidate)?;
        if encoded_len <= SYNOE_MAX_ENVELOPE_BYTES {
            return Ok(candidate);
        }

        for &key in trimmable_excerpt_keys {
            let Some(existing) = candidate.payload.get(key).cloned() else {
                continue;
            };

            if let Value::String(text) = existing {
                let char_boundaries: Vec<usize> = text
                    .char_indices()
                    .map(|(idx, _)| idx)
                    .chain(std::iter::once(text.len()))
                    .collect();

                // Check if even an empty string fits.
                candidate
                    .payload
                    .insert(key.to_string(), Value::String(String::new()));
                if serialized_len(&candidate)? > SYNOE_MAX_ENVELOPE_BYTES {
                    candidate.payload.remove(key);
                } else {
                    // Binary search for the longest UTF-8 prefix that fits within the limit.
                    let mut low = 0usize;
                    let mut high = char_boundaries.len() - 1;
                    let mut best = 0usize;
                    while low <= high {
                        let mid = (low + high) / 2;
                        let cut = char_boundaries[mid];
                        candidate
                            .payload
                            .insert(key.to_string(), Value::String(text[..cut].to_string()));
                        if serialized_len(&candidate)? <= SYNOE_MAX_ENVELOPE_BYTES {
                            best = cut;
                            low = mid + 1;
                        } else if mid == 0 {
                            break;
                        } else {
                            high = mid - 1;
                        }
                    }
                    candidate
                        .payload
                        .insert(key.to_string(), Value::String(text[..best].to_string()));
                }
            } else {
                candidate.payload.remove(key);
            }

            encoded_len = serialized_len(&candidate)?;
            if encoded_len <= SYNOE_MAX_ENVELOPE_BYTES {
                return Ok(candidate);
            }
        }

        Err(SynoeV1Error::PayloadTooLarge {
            max_bytes: SYNOE_MAX_ENVELOPE_BYTES,
            actual_bytes: encoded_len,
        })
    }

    /// Serializes this envelope to JSON after checking depth and full serialized UTF-8 byte limits.
    pub fn to_json_checked(&self) -> Result<String, SynoeV1Error> {
        let depth = json_depth(&Value::Object(self.payload.clone())) + 1;
        if depth > SYNOE_MAX_JSON_DEPTH {
            return Err(SynoeV1Error::JsonDepthExceeded {
                max_depth: SYNOE_MAX_JSON_DEPTH,
                actual_depth: depth,
            });
        }
        let encoded = serde_json::to_string(self).map_err(|err| SynoeV1Error::InvalidJson {
            reason: err.to_string(),
        })?;
        if encoded.len() > SYNOE_MAX_ENVELOPE_BYTES {
            return Err(SynoeV1Error::PayloadTooLarge {
                max_bytes: SYNOE_MAX_ENVELOPE_BYTES,
                actual_bytes: encoded.len(),
            });
        }
        Ok(encoded)
    }

    /// Computes a canonical SHA-256 digest of the envelope's idempotency-relevant content.
    pub fn canonical_digest(&self) -> Result<String, SynoeV1Error> {
        let mut root = BTreeMap::new();
        root.insert("protocol_version", Value::from(self.protocol_version));
        root.insert("project_id", Value::from(self.project_id.as_str()));
        root.insert("session_id", Value::from(self.session_id.as_str()));
        root.insert("goal_id", Value::from(self.goal_id.as_str()));
        if let Some(ref run_id) = self.run_id {
            root.insert("run_id", Value::from(run_id.as_str()));
        }
        root.insert("task_id", Value::from(self.task_id.as_str()));
        root.insert("attempt_id", Value::from(self.attempt_id.as_str()));
        root.insert("command_id", Value::from(self.command_id.as_str()));
        root.insert("generation", Value::from(self.generation));
        root.insert("kind", Value::from(self.kind.as_str()));
        root.insert(
            "payload",
            canonicalize_value(&Value::Object(self.payload.clone())),
        );
        if let Some(ref version) = self.contract_version {
            root.insert("contract_version", Value::from(version.as_str()));
        }
        if let Some(ref version) = self.policy_version {
            root.insert("policy_version", Value::from(version.as_str()));
        }
        if let Some(ref cref) = self.content_ref {
            let cref_val = serde_json::to_value(cref).map_err(|err| SynoeV1Error::InvalidJson {
                reason: err.to_string(),
            })?;
            root.insert("content_ref", canonicalize_value(&cref_val));
        }

        let bytes = serde_json::to_vec(&root).map_err(|err| SynoeV1Error::InvalidJson {
            reason: err.to_string(),
        })?;
        Ok(sha256_hex(&bytes))
    }
}

/// Deterministic error variants emitted by Synoe v1 validation, dispatch, and state guards.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SynoeV1Error {
    #[error("invalid JSON envelope: {reason}")]
    InvalidJson { reason: String },

    #[error("envelope root must be a JSON object")]
    InvalidEnvelopeType,

    #[error("missing required field '{field}'")]
    MissingField { field: String },

    #[error("empty or whitespace-only field '{field}'")]
    EmptyField { field: String },

    #[error("unknown top-level field '{field}'")]
    UnknownField { field: String },

    #[error("forbidden high-risk field '{field}'")]
    ForbiddenHighRiskField { field: String },

    #[error("protocol version mismatch: expected {expected}, got {actual}")]
    VersionMismatch { expected: u32, actual: String },

    #[error("incompatible contract_version: {reason}")]
    ContractVersionIncompatible { reason: String },

    #[error("invalid generation {generation}: must be >= 1")]
    InvalidGeneration { generation: u64 },

    #[error("stale generation {actual}: current generation is {current}")]
    StaleGeneration { current: u64, actual: u64 },

    #[error("unsupported managed message kind '{kind}'")]
    UnsupportedKind { kind: String },

    #[error("payload must be a JSON object")]
    NonObjectPayload,

    #[error("serialized envelope exceeds limit: {actual_bytes} > {max_bytes} bytes")]
    PayloadTooLarge {
        max_bytes: usize,
        actual_bytes: usize,
    },

    #[error("JSON nesting depth exceeds limit: {actual_depth} > {max_depth}")]
    JsonDepthExceeded {
        max_depth: usize,
        actual_depth: usize,
    },

    #[error("invalid schema_digest '{digest}': expected 64 lowercase hex characters")]
    InvalidSchemaDigest { digest: String },

    #[error("schema_digest mismatch: expected '{expected}', got '{actual}'")]
    SchemaDigestMismatch { expected: String, actual: String },

    #[error("invalid content_ref sha256 digest '{digest}': expected 64 lowercase hex characters")]
    InvalidContentRefDigest { digest: String },

    #[error("content_ref '{ref_id}' uses an arbitrary or unsafe path")]
    ArbitraryContentRefPath { ref_id: String },

    #[error(
        "cross-project content_ref denied: envelope project '{envelope_project}', ref project '{ref_project}'"
    )]
    CrossProjectContentRef {
        envelope_project: String,
        ref_project: String,
    },

    #[error("content_ref '{ref_id}' expired at {expires_at_ms} (now={now_ms})")]
    ExpiredContentRef {
        ref_id: String,
        expires_at_ms: u64,
        now_ms: u64,
    },

    #[error("missing or denied authorization grant")]
    MissingAuthorization,

    #[error("unauthorized identity for '{field}': expected '{expected}', got '{actual}'")]
    UnauthorizedIdentity {
        field: String,
        expected: String,
        actual: String,
    },

    #[error(
        "conflicting replay for command '{command_id}': existing digest '{existing_digest}', incoming '{incoming_digest}'"
    )]
    ConflictingReplay {
        command_id: String,
        existing_digest: String,
        incoming_digest: String,
    },

    #[error("refusing to truncate protected payload field '{field}'")]
    ProtectedFieldTruncationForbidden { field: String },

    #[error("illegal state transition from {from:?} to {to:?}")]
    IllegalStateTransition {
        from: SynoeControlState,
        to: SynoeControlState,
    },

    #[error("invalid stop_receipt payload: {reason}")]
    InvalidReceiptPayload { reason: String },

    #[error("unmatched stop_receipt for unknown original_command_id '{original_command_id}'")]
    UnmatchedStopReceipt { original_command_id: String },

    #[error(
        "stop_receipt correlation mismatch for '{original_command_id}' field '{field}': expected '{expected}', got '{actual}'"
    )]
    StopReceiptCorrelationMismatch {
        original_command_id: String,
        field: String,
        expected: String,
        actual: String,
    },

    #[error(
        "late or regressive stop_receipt for '{original_command_id}': current status {current_status:?}, incoming {incoming_status:?}"
    )]
    LateStopReceipt {
        original_command_id: String,
        current_status: StopReceiptStatus,
        incoming_status: StopReceiptStatus,
    },
}

/// Result of checking a command against [`CommandIdempotencyGuard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyOutcome {
    Accepted,
    DuplicateNoop,
    ConflictingPayload {
        command_id: String,
        existing_digest: String,
        incoming_digest: String,
    },
}

/// Deduplicates commands by `(project_id, session_id, command_id)` and canonical content digest.
#[derive(Debug, Default)]
pub struct CommandIdempotencyGuard {
    seen: BTreeMap<(String, String, String), String>,
}

impl CommandIdempotencyGuard {
    /// Creates an empty idempotency guard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the previously recorded canonical digest for `envelope`, if any.
    #[must_use]
    pub fn lookup(&self, envelope: &SynoeEnvelopeV1) -> Option<&str> {
        let key = (
            envelope.project_id.clone(),
            envelope.session_id.clone(),
            envelope.command_id.clone(),
        );
        self.seen.get(&key).map(String::as_str)
    }

    /// Checks and records `envelope`.
    ///
    /// - First occurrence returns [`IdempotencyOutcome::Accepted`].
    /// - Exact repeat returns [`IdempotencyOutcome::DuplicateNoop`].
    /// - Same command key with different canonical content returns
    ///   [`IdempotencyOutcome::ConflictingPayload`].
    pub fn check_and_record(
        &mut self,
        envelope: &SynoeEnvelopeV1,
    ) -> Result<IdempotencyOutcome, SynoeV1Error> {
        let key = (
            envelope.project_id.clone(),
            envelope.session_id.clone(),
            envelope.command_id.clone(),
        );
        let digest = envelope.canonical_digest()?;

        if let Some(existing_digest) = self.seen.get(&key) {
            if existing_digest == &digest {
                return Ok(IdempotencyOutcome::DuplicateNoop);
            }
            return Ok(IdempotencyOutcome::ConflictingPayload {
                command_id: envelope.command_id.clone(),
                existing_digest: existing_digest.clone(),
                incoming_digest: digest,
            });
        }

        self.seen.insert(key, digest);
        Ok(IdempotencyOutcome::Accepted)
    }

    /// Number of unique command keys recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Returns `true` when no commands have been recorded yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// Enforces positive, non-regressing monotonic generation numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenerationGuard {
    current: u64,
}

impl GenerationGuard {
    /// Creates a new guard starting at `initial_generation` (must be `>= 1`).
    pub fn new(initial_generation: u64) -> Result<Self, SynoeV1Error> {
        if initial_generation == 0 {
            return Err(SynoeV1Error::InvalidGeneration { generation: 0 });
        }
        Ok(Self {
            current: initial_generation,
        })
    }

    /// Returns the active generation.
    #[must_use]
    pub const fn current(&self) -> u64 {
        self.current
    }

    /// Validates `generation` and advances `current` when `generation > current`.
    pub fn check_and_advance(&mut self, generation: u64) -> Result<u64, SynoeV1Error> {
        if generation == 0 {
            return Err(SynoeV1Error::InvalidGeneration { generation: 0 });
        }
        if generation < self.current {
            return Err(SynoeV1Error::StaleGeneration {
                current: self.current,
                actual: generation,
            });
        }
        self.current = generation;
        Ok(self.current)
    }
}

/// Lifecycle state for Synoe v1 task control envelopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SynoeControlState {
    Pending,
    Authorized,
    Running,
    StopRequested,
    Stopped,
    Verifying,
    PendingDelivery,
    Completed,
    Failed,
    Cancelled,
}

/// Validates a control-state transition, rejecting illegal or post-terminal transitions.
pub fn validate_state_transition(
    from: SynoeControlState,
    to: SynoeControlState,
) -> Result<SynoeControlState, SynoeV1Error> {
    use SynoeControlState::{
        Authorized, Cancelled, Completed, Failed, Pending, PendingDelivery, Running, StopRequested,
        Stopped, Verifying,
    };

    let allowed = matches!(
        (from, to),
        (Pending, Authorized | Cancelled | Failed)
            | (Authorized, Running | StopRequested | Cancelled | Failed)
            | (Running, StopRequested | Verifying | Failed)
            | (StopRequested, Stopped | Failed)
            | (
                Verifying,
                PendingDelivery | Running | StopRequested | Failed
            )
            | (PendingDelivery, Completed | Failed | Cancelled)
    );

    if allowed {
        Ok(to)
    } else {
        Err(SynoeV1Error::IllegalStateTransition { from, to })
    }
}

fn require_non_empty(field: &str, value: &str) -> Result<(), SynoeV1Error> {
    if value.trim().is_empty() {
        return Err(SynoeV1Error::EmptyField {
            field: field.to_string(),
        });
    }
    Ok(())
}

fn verify_identity_field(field: &str, expected: &str, actual: &str) -> Result<(), SynoeV1Error> {
    if expected != actual {
        return Err(SynoeV1Error::UnauthorizedIdentity {
            field: field.to_string(),
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

fn verify_stop_correlation(
    original_command_id: &str,
    field: &str,
    expected: &str,
    actual: &str,
) -> Result<(), SynoeV1Error> {
    if expected != actual {
        return Err(SynoeV1Error::StopReceiptCorrelationMismatch {
            original_command_id: original_command_id.to_string(),
            field: field.to_string(),
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

fn is_allowed_stop_receipt_progression(
    current: StopReceiptStatus,
    incoming: StopReceiptStatus,
) -> bool {
    matches!(
        (current, incoming),
        (
            StopReceiptStatus::AcceptedPendingVerification,
            StopReceiptStatus::EgressClosedPendingInFlight
                | StopReceiptStatus::EgressClosedConfirmed
        ) | (
            StopReceiptStatus::EgressClosedPendingInFlight,
            StopReceiptStatus::EgressClosedPendingInFlight
                | StopReceiptStatus::EgressClosedConfirmed
        )
    )
}

fn is_valid_kind_suffix(suffix: &str) -> bool {
    let mut bytes = suffix.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !matches!(first, b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-'))
}

fn serialized_len(envelope: &SynoeEnvelopeV1) -> Result<usize, SynoeV1Error> {
    serde_json::to_string(envelope)
        .map(|s| s.len())
        .map_err(|err| SynoeV1Error::InvalidJson {
            reason: err.to_string(),
        })
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_arbitrary_path(ref_id: &str) -> bool {
    if ref_id.contains('\0')
        || ref_id.contains('/')
        || ref_id.contains('\\')
        || ref_id.contains("..")
        || ref_id.contains("://")
    {
        return true;
    }
    let bytes = ref_id.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn json_depth(value: &Value) -> usize {
    match value {
        Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
        _ => 0,
    }
}

fn find_high_risk_field(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                if HIGH_RISK_FIELDS.contains(&key.as_str()) {
                    return Some(key.clone());
                }
                if let Some(found) = find_high_risk_field(val) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_high_risk_field),
        _ => None,
    }
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}
