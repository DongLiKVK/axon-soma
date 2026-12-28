//! Synoe v1 cross-repo envelope contract, guardrails, and schema digest helpers.
//!
//! # Module Governance (§20.3)
//! - **Responsibility**: Defines [`SynoeEnvelopeV1`], [`ControlledContentRef`], deterministic
//!   payload/depth/version/generation/high-risk-field/content-ref validation,
//!   [`CommandIdempotencyGuard`], [`GenerationGuard`], control-state transition validation,
//!   and the canonical v1 schema SHA-256 digest.
//! - **Single owner**: `crates/axon-protocol` (`synoe_v1`).
//! - **Allowed callers**: `axon-session`, `axon-gateway`, `soma-core`, `soma-desktop`, and
//!   cross-repo contract test harnesses.
//! - **Failure modes**: Version mismatch, non-positive or stale generation, payload exceeding
//!   6,144 UTF-8 bytes (§14.6), JSON depth exceeding 16, non-object payload, unknown top-level
//!   fields, forbidden high-risk fields anywhere in envelope or payload, expired/cross-project/
//!   arbitrary-path content references (U03), illegal control-state transitions, and duplicate or
//!   conflicting commands.
//! - **Recovery command**: `cargo test -p axon-protocol --locked --offline --test synoe_v1_contract`
//! - **Tests**: `crates/axon-protocol/tests/synoe_v1_contract.rs` and
//!   `crates/axon-protocol/fixtures/synoe_v1/*.json`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::encoding::sha256_hex;

/// Integer wire protocol version required for all Synoe v1 envelopes.
pub const SYNOE_PROTOCOL_VERSION_V1: u32 = 1;

/// Maximum UTF-8 serialized payload size in bytes for v1 stage entry points (§14.6).
pub const SYNOE_MAX_PAYLOAD_BYTES: usize = 6_144;

/// Maximum allowed JSON nesting depth for a v1 envelope (root object = depth 1).
pub const SYNOE_MAX_JSON_DEPTH: usize = 16;

/// Canonical schema identifier string for Synoe v1 envelopes.
pub const SYNOE_V1_SCHEMA_ID: &str = "synoe.envelope.v1";

/// Canonical schema descriptor hashed by [`synoe_v1_schema_digest`].
pub const SYNOE_V1_SCHEMA_DESCRIPTOR: &str = concat!(
    "{",
    "\"schema_id\":\"synoe.envelope.v1\",",
    "\"protocol_version\":1,",
    "\"max_payload_bytes\":6144,",
    "\"max_json_depth\":16,",
    "\"required_fields\":[\"protocol_version\",\"project_id\",\"session_id\",\"goal_id\",\"task_id\",\"attempt_id\",\"command_id\",\"generation\",\"kind\",\"payload\"],",
    "\"optional_fields\":[\"schema_digest\",\"contract_version\",\"policy_version\",\"emitted_at_ms\",\"content_ref\"],",
    "\"content_ref_fields\":[\"ref_id\",\"project_id\",\"purpose\",\"sha256\",\"byte_len\",\"expires_at_ms\"],",
    "\"high_risk_fields\":[\"bypass_budget\",\"force_paid\",\"skip_verify\",\"override_policy\",\"raw_credentials\",\"allow_untrusted_merge\",\"unsafe_exec\",\"arbitrary_file_path\"]",
    "}"
);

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

/// Returns the lowercase 64-character SHA-256 hex digest of the canonical v1 schema descriptor.
#[must_use]
pub fn synoe_v1_schema_digest() -> String {
    sha256_hex(SYNOE_V1_SCHEMA_DESCRIPTOR.as_bytes())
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
    pub fn from_json_checked(
        raw_json: &str,
        ctx: SynoeValidationContext,
    ) -> Result<Self, SynoeV1Error> {
        let value: Value =
            serde_json::from_str(raw_json).map_err(|err| SynoeV1Error::InvalidJson {
                reason: err.to_string(),
            })?;
        Self::from_value_checked(value, ctx)
    }

    /// Validates a parsed [`serde_json::Value`] and converts it into [`SynoeEnvelopeV1`].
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
        require_non_empty("task_id", &self.task_id)?;
        require_non_empty("attempt_id", &self.attempt_id)?;
        require_non_empty("command_id", &self.command_id)?;
        require_non_empty("kind", &self.kind)?;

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
        }
        if let Some(ref version) = self.contract_version {
            require_non_empty("contract_version", version)?;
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

        let payload_bytes =
            serde_json::to_vec(&self.payload).map_err(|err| SynoeV1Error::InvalidJson {
                reason: err.to_string(),
            })?;
        if payload_bytes.len() > SYNOE_MAX_PAYLOAD_BYTES {
            return Err(SynoeV1Error::PayloadTooLarge {
                max_bytes: SYNOE_MAX_PAYLOAD_BYTES,
                actual_bytes: payload_bytes.len(),
            });
        }

        if let Some(ref content_ref) = self.content_ref {
            content_ref.validate(&self.project_id, ctx.now_ms)?;
        }

        Ok(())
    }

    /// Serializes this envelope to JSON after checking payload size and depth limits.
    pub fn to_json_checked(&self) -> Result<String, SynoeV1Error> {
        let payload_bytes =
            serde_json::to_vec(&self.payload).map_err(|err| SynoeV1Error::InvalidJson {
                reason: err.to_string(),
            })?;
        if payload_bytes.len() > SYNOE_MAX_PAYLOAD_BYTES {
            return Err(SynoeV1Error::PayloadTooLarge {
                max_bytes: SYNOE_MAX_PAYLOAD_BYTES,
                actual_bytes: payload_bytes.len(),
            });
        }
        let depth = json_depth(&Value::Object(self.payload.clone())) + 1;
        if depth > SYNOE_MAX_JSON_DEPTH {
            return Err(SynoeV1Error::JsonDepthExceeded {
                max_depth: SYNOE_MAX_JSON_DEPTH,
                actual_depth: depth,
            });
        }
        serde_json::to_string(self).map_err(|err| SynoeV1Error::InvalidJson {
            reason: err.to_string(),
        })
    }

    /// Computes a canonical SHA-256 digest of the envelope's idempotency-relevant content.
    pub fn canonical_digest(&self) -> Result<String, SynoeV1Error> {
        let mut root = BTreeMap::new();
        root.insert("protocol_version", Value::from(self.protocol_version));
        root.insert("project_id", Value::from(self.project_id.as_str()));
        root.insert("session_id", Value::from(self.session_id.as_str()));
        root.insert("goal_id", Value::from(self.goal_id.as_str()));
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

/// Deterministic error variants emitted by Synoe v1 validation and state guards.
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

    #[error("invalid generation {generation}: must be >= 1")]
    InvalidGeneration { generation: u64 },

    #[error("stale generation {actual}: current generation is {current}")]
    StaleGeneration { current: u64, actual: u64 },

    #[error("payload must be a JSON object")]
    NonObjectPayload,

    #[error("serialized payload exceeds limit: {actual_bytes} > {max_bytes} bytes")]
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

    #[error("illegal state transition from {from:?} to {to:?}")]
    IllegalStateTransition {
        from: SynoeControlState,
        to: SynoeControlState,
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
