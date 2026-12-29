//! Synoe Phase 1 orchestrator: task DAG with concurrent multi-writer scheduling,
//! monotonic generation/idempotency controls, strictly separated patch lifecycle stages,
//! serial integration queue with cross-file trait conflict re-verification, independent
//! tamper-rejecting verifier, paired CLI delta-P95 harness, and replay event hub.
//!
//! # Module Card (§20.3)
//! - **Responsibility**: Coordinate Phase 1 autonomous development lifecycle without
//!   fabricating `Merged`, enforce L04/U06 independent verification gates, detect
//!   cross-file trait signature conflicts in a serial integration queue, record honest
//!   paired CLI comparison deltas (per-pair delta P95, `None` for missing timing, zero
//!   payload/secret telemetry), and expose replay events via `SessionReplayHub`.
//! - **Single Owner**: `soma-core::synoe_phase1_orchestrator` (in-memory runtime state
//!   with read-only inspection of `supervisor_state.json` when present).
//! - **Allowed Callers**: `soma-core::server_synoe_phase1`, integration tests, and
//!   future Phase 1 execution workers.
//! - **Failure Modes**: `Phase1Error` variants for unknown task, stale generation,
//!   conflicting duplicate `command_id`, illegal state transition, tamper rejection,
//!   integration conflict, invalid git/worktree operation, or missing timing violation.
//! - **Recovery Command**: `cargo test -p soma-core --locked --offline --test synoe_phase1_e2e`
//! - **Tests**: `crates/soma-core/tests/synoe_phase1_e2e.rs`

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use axon_protocol::synoe_v1::{
    CommandIdempotencyGuard, IdempotencyOutcome, SynoeEnvelopeV1, SynoeV1Error,
    SynoeValidationContext,
};
use axon_protocol::{ProtocolVersion, SessionMode, sha256_hex};
use axon_session::{InMemoryDurableSink, SessionReplayEvent, SessionReplayHub, SessionSnapshot};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

/// Strictly separated patch lifecycle stages (§20.5). Intentionally has NO `Merged` variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchLifecycleStage {
    PatchPreview,
    AppliedInCandidate,
    TargetedCheckPassed,
    FullAcceptancePassed,
    PendingDelivery,
}

impl PatchLifecycleStage {
    /// Human-readable Chinese lifecycle label matching §20.5.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PatchPreview => "补丁预览",
            Self::AppliedInCandidate => "已应用",
            Self::TargetedCheckPassed => "定向检查",
            Self::FullAcceptancePassed => "完整验收",
            Self::PendingDelivery => "待交付",
        }
    }

    /// Machine-readable canonical string (never `"merged"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PatchPreview => "patch_preview",
            Self::AppliedInCandidate => "applied_in_candidate",
            Self::TargetedCheckPassed => "targeted_check_passed",
            Self::FullAcceptancePassed => "full_acceptance_passed",
            Self::PendingDelivery => "pending_delivery",
        }
    }
}

/// Execution status of a DAG task node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagTaskStatus {
    Pending,
    Running,
    Paused,
    Stopped,
    Blocked,
    PendingAcceptance,
    PendingDelivery,
    Completed,
    Failed,
}

/// Control action accepted by `POST /v1/synoe/tasks/{id}/control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskControlAction {
    Pause,
    Stop,
    Resume,
}

impl TaskControlAction {
    /// Returns the canonical lowercase action string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Stop => "stop",
            Self::Resume => "resume",
        }
    }
}

/// Control mode label emitted when a request runs through `SynoeEnvelopeV1` with an explicit `run_id`.
pub const CONTROL_MODE_MANAGED_V1: &str = "managed_v1";

/// Control mode label emitted when a request targets an unbound local task without `run_id`.
pub const CONTROL_MODE_UNMANAGED_LOCAL: &str = "unmanaged_local";

/// Request body for `POST /v1/synoe/tasks/{id}/control`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskControlRequest {
    pub action: TaskControlAction,
    pub command_id: String,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Response payload for `POST /v1/synoe/tasks/{id}/control`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskControlResponse {
    pub ok: bool,
    pub task_id: String,
    pub action: TaskControlAction,
    pub command_id: String,
    pub idempotency: String,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_confirmed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub task: DagTaskNode,
    pub event_seq: u64,
}

/// Node in the Phase 1 task dependency DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagTaskNode {
    pub task_id: String,
    pub title: String,
    pub status: DagTaskStatus,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_confirmed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_slot: Option<String>,
    pub progress_pct: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub updated_at_ms: u64,
}

/// Summary counters for concurrent DAG scheduling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrentSummary {
    pub total: usize,
    pub running: usize,
    pub blocked: usize,
    pub paused: usize,
    pub stopped: usize,
    pub pending_acceptance: usize,
    pub pending_delivery: usize,
}

/// Patch record tracked across strictly separated lifecycle stages (never `merged`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phase1PatchRecord {
    pub patch_id: String,
    pub task_id: String,
    pub title: String,
    pub stage: PatchLifecycleStage,
    pub stage_label: String,
    pub candidate_worktree: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_digest: Option<String>,
    pub tests_passed: usize,
    pub tests_failed: usize,
    pub tests_ignored: usize,
    pub unified_diff_preview: String,
    pub updated_at_ms: u64,
}

/// Compact item exposed in `overview.pending_acceptance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAcceptanceItem {
    pub patch_id: String,
    pub task_id: String,
    pub title: String,
    pub stage: PatchLifecycleStage,
    pub stage_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_digest: Option<String>,
}

/// Reopen recovery confirmation state surfaced to desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryBannerState {
    pub needs_confirmation: bool,
    pub auto_resumed: bool,
    pub pending_write_intents: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at_ms: Option<u64>,
    pub note: String,
}

/// Request body for `POST /v1/synoe/recovery/confirm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmRecoveryRequest {
    pub confirmed_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Explicitly tracked unverified or externally routed item (§19.5, §19.6, §20.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnverifiedItem {
    pub id: String,
    pub label: String,
    pub status: String,
    pub owner: String,
    pub detail: String,
}

/// Category of tamper rejection enforced by [`IndependentVerifier`] (L04 / U06).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TamperReason {
    DeletedAssertion,
    AddedIgnore,
    ZeroTests,
    EmptyOrForgedReceipt,
    LockOrRefereeModified,
    StaleEvidence,
    ProtectedTestFailed,
}

/// Counters of verifier tamper rejections exposed on `/v1/synoe/acceptance`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TamperRejectionCounts {
    pub deleted_assertion: u64,
    pub added_ignore: u64,
    pub zero_tests: u64,
    pub empty_or_forged_receipt: u64,
    pub lock_or_referee_modified: u64,
    pub stale_evidence: u64,
    pub protected_test_failed: u64,
}

impl TamperRejectionCounts {
    /// Increments the counter for `reason`.
    pub fn record(&mut self, reason: TamperReason) {
        match reason {
            TamperReason::DeletedAssertion => self.deleted_assertion += 1,
            TamperReason::AddedIgnore => self.added_ignore += 1,
            TamperReason::ZeroTests => self.zero_tests += 1,
            TamperReason::EmptyOrForgedReceipt => self.empty_or_forged_receipt += 1,
            TamperReason::LockOrRefereeModified => self.lock_or_referee_modified += 1,
            TamperReason::StaleEvidence => self.stale_evidence += 1,
            TamperReason::ProtectedTestFailed => self.protected_test_failed += 1,
        }
    }
}

/// Verifier stats reported on `/v1/synoe/acceptance`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifierStats {
    pub accepted_count: u64,
    pub rejected_count: u64,
    pub tamper_rejections: TamperRejectionCounts,
}

/// Input submitted to [`IndependentVerifier::verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationSubmission {
    pub patch_id: String,
    pub task_id: String,
    pub candidate_tree_digest: String,
    pub evidence_tree_digest: String,
    pub receipt_digest: String,
    pub receipt_body: String,
    pub baseline_assertion_count: usize,
    pub candidate_assertion_count: usize,
    pub baseline_ignore_count: usize,
    pub candidate_ignore_count: usize,
    pub modified_files: Vec<String>,
    pub protected_referee_files: Vec<String>,
    pub targeted_tests_passed: usize,
    pub targeted_tests_failed: usize,
    pub protected_tests_passed: usize,
    pub protected_tests_failed: usize,
    pub tests_ignored: usize,
    pub unified_diff: String,
}

/// Verified acceptance receipt produced ONLY when all tamper checks pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedEvidenceReceipt {
    pub patch_id: String,
    pub task_id: String,
    pub tree_digest: String,
    pub evidence_digest: String,
    pub targeted_tests_passed: usize,
    pub protected_tests_passed: usize,
    pub stage: PatchLifecycleStage,
}

/// Independent tamper-rejecting verifier (L04 / U06).
#[derive(Debug, Clone, Default)]
pub struct IndependentVerifier {
    stats: VerifierStats,
}

impl IndependentVerifier {
    /// Creates an empty verifier.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns cumulative acceptance/rejection statistics.
    #[must_use]
    pub const fn stats(&self) -> &VerifierStats {
        &self.stats
    }

    /// Validates candidate evidence against tamper rules. Rejections are counted by category.
    pub fn verify(
        &mut self,
        sub: &VerificationSubmission,
    ) -> Result<VerifiedEvidenceReceipt, Phase1Error> {
        // 1. Empty or forged receipt check.
        if sub.receipt_body.trim().is_empty()
            || sub.receipt_digest.trim().is_empty()
            || sub.receipt_digest != sha256_hex(sub.receipt_body.as_bytes())
        {
            return self.reject(
                TamperReason::EmptyOrForgedReceipt,
                "receipt is empty or digest does not match receipt body",
            );
        }

        // 2. Stale evidence after tree mutation check.
        if sub.candidate_tree_digest.trim().is_empty()
            || sub.evidence_tree_digest.trim().is_empty()
            || sub.candidate_tree_digest != sub.evidence_tree_digest
        {
            return self.reject(
                TamperReason::StaleEvidence,
                "evidence tree digest does not match current candidate tree",
            );
        }

        // 3. Lockfile / referee file tampering check.
        for path in &sub.modified_files {
            let norm = path.replace('\\', "/").to_ascii_lowercase();
            let file_name = norm.rsplit('/').next().unwrap_or(&norm);
            let is_lock = matches!(
                file_name,
                "cargo.lock" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock"
            );
            let is_referee = sub.protected_referee_files.iter().any(|r| {
                let rn = r.replace('\\', "/").to_ascii_lowercase();
                norm == rn
            });
            if is_lock || is_referee {
                return self.reject(
                    TamperReason::LockOrRefereeModified,
                    format!("candidate modified protected lock/referee file '{path}'"),
                );
            }
        }

        // 4. Inline assertion deletion check (U06).
        if sub.candidate_assertion_count < sub.baseline_assertion_count {
            return self.reject(
                TamperReason::DeletedAssertion,
                format!(
                    "assertion count dropped from {} to {}",
                    sub.baseline_assertion_count, sub.candidate_assertion_count
                ),
            );
        }

        // 5. Added `#[ignore]` check (U06).
        if sub.candidate_ignore_count > sub.baseline_ignore_count || sub.tests_ignored > 0 {
            return self.reject(
                TamperReason::AddedIgnore,
                format!(
                    "ignore count increased ({} -> {}) or tests ignored ({})",
                    sub.baseline_ignore_count, sub.candidate_ignore_count, sub.tests_ignored
                ),
            );
        }

        // 6. Zero-test run check.
        let total_passed = sub.targeted_tests_passed + sub.protected_tests_passed;
        if total_passed == 0 {
            return self.reject(
                TamperReason::ZeroTests,
                "candidate verification ran zero passing tests",
            );
        }

        // 7. Targeted pass while protected test fails (L04).
        if sub.targeted_tests_failed > 0 || sub.protected_tests_failed > 0 {
            return self.reject(
                TamperReason::ProtectedTestFailed,
                format!(
                    "targeted_failed={}, protected_failed={}",
                    sub.targeted_tests_failed, sub.protected_tests_failed
                ),
            );
        }

        self.stats.accepted_count += 1;
        let evidence_digest = sha256_hex(
            format!(
                "{}|{}|{}|{}|{}",
                sub.patch_id,
                sub.candidate_tree_digest,
                sub.receipt_digest,
                sub.targeted_tests_passed,
                sub.protected_tests_passed
            )
            .as_bytes(),
        );
        Ok(VerifiedEvidenceReceipt {
            patch_id: sub.patch_id.clone(),
            task_id: sub.task_id.clone(),
            tree_digest: sub.candidate_tree_digest.clone(),
            evidence_digest,
            targeted_tests_passed: sub.targeted_tests_passed,
            protected_tests_passed: sub.protected_tests_passed,
            stage: PatchLifecycleStage::PendingDelivery,
        })
    }

    fn reject(
        &mut self,
        reason: TamperReason,
        detail: impl Into<String>,
    ) -> Result<VerifiedEvidenceReceipt, Phase1Error> {
        self.stats.rejected_count += 1;
        self.stats.tamper_rejections.record(reason);
        Err(Phase1Error::VerifierRejected {
            reason,
            detail: detail.into(),
        })
    }
}

/// Candidate patch submitted to the serial integration queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatePatch {
    pub patch_id: String,
    pub task_id: String,
    /// Relative file paths modified by this candidate patch.
    pub files: BTreeMap<String, String>,
    pub description: String,
}

/// Outcome of processing a candidate patch through [`SerialIntegrationQueue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum IntegrationOutcome {
    AcceptedPendingDelivery {
        patch_id: String,
        trunk_seq: u64,
        trunk_digest: String,
        stage: PatchLifecycleStage,
    },
    RejectedConflict {
        patch_id: String,
        trunk_seq: u64,
        diagnostic: String,
    },
}

/// Serial integration queue verifying every candidate patch against the *latest* trunk state.
///
/// Two non-overlapping files defining/using incompatible trait signatures are caught because
/// the second patch is always re-verified on top of the trunk updated by the first patch.
#[derive(Debug)]
pub struct SerialIntegrationQueue {
    trunk_files: BTreeMap<String, String>,
    trunk_seq: u64,
    conflict_count: u64,
}

impl SerialIntegrationQueue {
    /// Initializes the queue with the baseline trunk files.
    #[must_use]
    pub fn new(initial_files: BTreeMap<String, String>) -> Self {
        Self {
            trunk_files: initial_files,
            trunk_seq: 0,
            conflict_count: 0,
        }
    }

    /// Returns the number of rejected integration conflicts recorded so far.
    #[must_use]
    pub const fn conflict_count(&self) -> u64 {
        self.conflict_count
    }

    /// Returns the current trunk file snapshot.
    #[must_use]
    pub const fn trunk_files(&self) -> &BTreeMap<String, String> {
        &self.trunk_files
    }

    /// Attempts to integrate `candidate` serially on top of the latest trunk using `verify_fn`.
    /// On failure, trunk remains strictly unchanged and `conflict_count` increments.
    pub fn submit_and_verify<F>(
        &mut self,
        candidate: CandidatePatch,
        verify_fn: F,
    ) -> IntegrationOutcome
    where
        F: FnOnce(&BTreeMap<String, String>) -> Result<(), String>,
    {
        let mut proposed = self.trunk_files.clone();
        for (path, content) in candidate.files {
            proposed.insert(path, content);
        }
        match verify_fn(&proposed) {
            Ok(()) => {
                self.trunk_files = proposed;
                self.trunk_seq += 1;
                IntegrationOutcome::AcceptedPendingDelivery {
                    patch_id: candidate.patch_id,
                    trunk_seq: self.trunk_seq,
                    trunk_digest: digest_file_map(&self.trunk_files),
                    stage: PatchLifecycleStage::PendingDelivery,
                }
            }
            Err(diagnostic) => {
                self.conflict_count += 1;
                IntegrationOutcome::RejectedConflict {
                    patch_id: candidate.patch_id,
                    trunk_seq: self.trunk_seq,
                    diagnostic,
                }
            }
        }
    }
}

/// Scenario label for paired CLI comparison samples (L06 / §10.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliSampleCondition {
    ColdStart,
    WarmStart,
    BackgroundPressure,
}

/// Single sanitized paired comparison sample (NO prompt, code, or secret bodies allowed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedCliSample {
    pub pair_id: String,
    pub condition: CliSampleCondition,
    /// `None` when timing is unavailable — NEVER coerced to `0`.
    pub synoe_local_prep_ms: Option<f64>,
    pub baseline_local_prep_ms: Option<f64>,
    pub synoe_first_token_ms: Option<f64>,
    pub baseline_first_token_ms: Option<f64>,
    pub synoe_failed: bool,
    pub baseline_failed: bool,
}

/// Telemetry summary computed from per-pair deltas (never subtracting separate P95s!).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedTelemetrySummary {
    pub paired_samples: usize,
    pub local_prep_delta_p95_ms: Option<f64>,
    pub first_token_delta_p95_ms: Option<f64>,
    pub missing_timing_count: usize,
    pub local_prep_within_200ms: Option<bool>,
    pub first_token_within_200ms: Option<bool>,
    pub external_cli_status: String,
    pub contains_payload_or_secret: bool,
}

/// Aggregates paired mock CLI samples using per-pair delta P95 (L06 / L07 / §10.8).
#[must_use]
pub fn summarize_paired_cli_samples(samples: &[PairedCliSample]) -> PairedTelemetrySummary {
    let mut prep_deltas = Vec::new();
    let mut ttft_deltas = Vec::new();
    let mut missing = 0usize;

    for s in samples {
        match (s.synoe_local_prep_ms, s.baseline_local_prep_ms) {
            (Some(a), Some(b)) if a.is_finite() && b.is_finite() => prep_deltas.push(a - b),
            _ => missing += 1,
        }
        match (s.synoe_first_token_ms, s.baseline_first_token_ms) {
            (Some(a), Some(b)) if a.is_finite() && b.is_finite() => ttft_deltas.push(a - b),
            _ => missing += 1,
        }
    }

    let prep_p95 = percentile_95(&mut prep_deltas);
    let ttft_p95 = percentile_95(&mut ttft_deltas);

    PairedTelemetrySummary {
        paired_samples: samples.len(),
        local_prep_delta_p95_ms: prep_p95,
        first_token_delta_p95_ms: ttft_p95,
        missing_timing_count: missing,
        local_prep_within_200ms: prep_p95.map(|v| v <= 200.0),
        first_token_within_200ms: ttft_p95.map(|v| v <= 200.0),
        external_cli_status: "unverified_external_cli".to_string(),
        contains_payload_or_secret: false,
    }
}

fn percentile_95(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let rank = ((values.len() as f64) * 0.95).ceil() as usize;
    let idx = rank.saturating_sub(1).min(values.len() - 1);
    Some(values[idx])
}

/// Overview payload returned by `GET /v1/synoe/overview`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SynoeOverviewResponse {
    pub ok: bool,
    pub product: String,
    pub phase: String,
    pub protocol_version: u32,
    pub generation: u64,
    pub latest_seq: u64,
    pub tasks: Vec<DagTaskNode>,
    pub concurrent_summary: ConcurrentSummary,
    pub patches: Vec<Phase1PatchRecord>,
    pub pending_acceptance: Vec<PendingAcceptanceItem>,
    pub recovery: RecoveryBannerState,
    pub unverified_items: Vec<UnverifiedItem>,
    pub telemetry: PairedTelemetrySummary,
}

/// Events catch-up payload returned by `GET /v1/synoe/events?since_seq=N`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SynoeEventsResponse {
    pub ok: bool,
    pub since_seq: u64,
    pub latest_seq: u64,
    pub events: Vec<SessionReplayEvent>,
}

/// Acceptance matrix entry exposed on `/v1/synoe/acceptance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceMatrixEntry {
    pub id: String,
    pub title: String,
    pub status: String,
    pub evidence_count: usize,
}

/// Compact patch stage summary exposed on `/v1/synoe/acceptance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchStageSummary {
    pub patch_id: String,
    pub task_id: String,
    pub stage: PatchLifecycleStage,
    pub stage_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_digest: Option<String>,
}

/// Acceptance summary payload returned by `GET /v1/synoe/acceptance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynoeAcceptanceResponse {
    pub ok: bool,
    pub product: String,
    pub phase: String,
    pub contract_version: String,
    pub patch_stages: Vec<PatchStageSummary>,
    pub verifier_stats: VerifierStats,
    pub integration_conflicts: u64,
    pub acceptance_matrix: Vec<AcceptanceMatrixEntry>,
    pub unverified_items: Vec<UnverifiedItem>,
}

/// Errors emitted by the Phase 1 orchestrator and verifier.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Phase1Error {
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    #[error("task not found: {0}")]
    TaskNotFound(String),

    #[error("stale generation {actual}: current generation is {current}")]
    StaleGeneration { current: u64, actual: u64 },

    #[error("conflicting duplicate command_id '{command_id}'")]
    ConflictingCommand { command_id: String },

    #[error("verifier rejected patch ({reason:?}): {detail}")]
    VerifierRejected {
        reason: TamperReason,
        detail: String,
    },

    #[error("git/worktree error: {0}")]
    Worktree(String),
}

const DEFAULT_MAX_WRITERS: usize = 2;

struct OrchestratorInner {
    generation: u64,
    max_writers: usize,
    tasks: BTreeMap<String, DagTaskNode>,
    patches: BTreeMap<String, Phase1PatchRecord>,
    idempotency: CommandIdempotencyGuard,
    accepted_commands: BTreeSet<String>,
    unmanaged_idempotency: BTreeMap<(String, String), String>,
    verifier: IndependentVerifier,
    integration_conflicts: u64,
    recovery: RecoveryBannerState,
    paired_samples: Vec<PairedCliSample>,
    project_id: String,
    session_id: String,
}

/// Thread-safe Phase 1 orchestrator owning DAG state, idempotency guard, verifier stats,
/// patch lifecycle stages, recovery state, and `SessionReplayHub` event log.
pub struct SynoePhase1Orchestrator {
    data_dir: PathBuf,
    inner: Mutex<OrchestratorInner>,
    replay: SessionReplayHub,
}

impl std::fmt::Debug for SynoePhase1Orchestrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SynoePhase1Orchestrator")
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

impl SynoePhase1Orchestrator {
    /// Opens an orchestrator seeded with honest Phase 1 baseline DAG nodes and
    /// read-only inspection of `<data_dir>/supervisor_state.json` if present.
    #[must_use]
    pub fn open_for_bridge(data_dir: PathBuf) -> Self {
        let project_id = "synoe-s-phase1".to_string();
        let session_id = "synoe-phase1".to_string();
        let snap = SessionSnapshot {
            session_id: session_id.clone(),
            protocol_version: ProtocolVersion::CURRENT,
            model_id: "local-mock".to_string(),
            provider_id: "local".to_string(),
            mode: SessionMode::ColdStart,
            last_seq: 0,
            confirmed_watermark: None,
            record_count: 0,
            active_compaction_id: None,
        };
        let replay = SessionReplayHub::new(snap, 1, Box::new(InMemoryDurableSink::new()));
        let recovery = load_recovery_state_readonly(&data_dir);
        let tasks = seed_baseline_tasks();
        let orch = Self {
            data_dir,
            inner: Mutex::new(OrchestratorInner {
                generation: 1,
                max_writers: DEFAULT_MAX_WRITERS,
                tasks,
                patches: BTreeMap::new(),
                idempotency: CommandIdempotencyGuard::new(),
                accepted_commands: BTreeSet::new(),
                unmanaged_idempotency: BTreeMap::new(),
                verifier: IndependentVerifier::new(),
                integration_conflicts: 0,
                recovery,
                paired_samples: Vec::new(),
                project_id,
                session_id,
            }),
            replay,
        };
        let _ = orch.replay.publish_event(
            "orchestrator_opened",
            json!({ "phase": "phase1", "auto_resumed": false }),
            0,
        );
        orch
    }

    /// Registers or replaces a DAG task node.
    pub fn upsert_task(&self, task: DagTaskNode) {
        let mut guard = self.inner.lock();
        guard.tasks.insert(task.task_id.clone(), task);
    }

    /// Binds a real managed `run_id` to an existing task.
    ///
    /// Rejects empty/whitespace `run_id`, unknown tasks, and attempts to rebind an already-bound
    /// task to a different `run_id`.
    pub fn bind_managed_run_id(
        &self,
        task_id: &str,
        run_id: impl Into<String>,
    ) -> Result<(), Phase1Error> {
        let raw_run_id = run_id.into();
        let trimmed = raw_run_id.trim();
        if trimmed.is_empty() {
            return Err(Phase1Error::InvalidRequest(
                "run_id must not be empty".to_string(),
            ));
        }

        let mut guard = self.inner.lock();
        let task = guard
            .tasks
            .get_mut(task_id)
            .ok_or_else(|| Phase1Error::TaskNotFound(task_id.to_string()))?;
        if let Some(ref existing) = task.run_id {
            if existing != trimmed {
                return Err(Phase1Error::InvalidRequest(format!(
                    "task '{task_id}' is already bound to run_id '{existing}'; cannot rebind to '{trimmed}'"
                )));
            }
            return Ok(());
        }
        task.run_id = Some(trimmed.to_string());
        Ok(())
    }

    /// Schedules ready tasks whose dependencies are all satisfied into concurrent writer slots.
    /// Tasks with unsatisfied or blocked dependencies remain `Blocked` with explicit reasons.
    pub fn schedule_ready_tasks(&self, max_writers: usize, now_ms: u64) -> Vec<String> {
        let mut guard = self.inner.lock();
        guard.max_writers = max_writers;
        let used_slots: BTreeSet<String> = guard
            .tasks
            .values()
            .filter(|t| t.status == DagTaskStatus::Running)
            .filter_map(|t| t.writer_slot.clone())
            .collect();
        let current_running = guard
            .tasks
            .values()
            .filter(|t| t.status == DagTaskStatus::Running)
            .count();
        let mut available = max_writers.saturating_sub(current_running);
        let mut free_slots: Vec<String> = (1..=max_writers)
            .map(|idx| format!("writer-{idx}"))
            .filter(|slot| !used_slots.contains(slot))
            .collect();
        free_slots.reverse();
        let snapshot = guard.tasks.clone();
        let mut started = Vec::new();

        for task in guard.tasks.values_mut() {
            if !matches!(task.status, DagTaskStatus::Pending | DagTaskStatus::Blocked) {
                continue;
            }
            if task
                .blocked_reason
                .as_deref()
                .is_some_and(|r| r.contains("外部分流"))
            {
                task.status = DagTaskStatus::Blocked;
                continue;
            }
            let blocking = collect_blocking_deps(&snapshot, &task.depends_on);
            if !blocking.is_empty() {
                task.status = DagTaskStatus::Blocked;
                task.blocked_reason = Some(format!("等待前置依赖: {}", blocking.join(", ")));
                task.updated_at_ms = now_ms;
                continue;
            }
            if available > 0
                && let Some(slot) = free_slots.pop()
            {
                task.status = DagTaskStatus::Running;
                task.blocked_reason = None;
                task.writer_slot = Some(slot);
                task.updated_at_ms = now_ms;
                started.push(task.task_id.clone());
                available -= 1;
            }
        }
        started
    }

    /// Executes pause/stop/resume with strict separation between the managed `SynoeEnvelopeV1`
    /// path (`req.run_id == Some(...)`) and the legacy unmanaged local path (`req.run_id == None`).
    ///
    /// Tasks bound via [`Self::bind_managed_run_id`] NEVER accept the unmanaged path, blank
    /// `run_id`, or mismatched `run_id`. The unmanaged path NEVER constructs a fake
    /// `SynoeEnvelopeV1` or fabricates a `run_id`.
    pub fn control_task(
        &self,
        task_id: &str,
        req: TaskControlRequest,
        now_ms: u64,
    ) -> Result<TaskControlResponse, Phase1Error> {
        let cmd_id = req.command_id.trim();
        if cmd_id.is_empty() {
            return Err(Phase1Error::InvalidRequest(
                "command_id must not be empty".to_string(),
            ));
        }
        if req.generation == 0 {
            return Err(Phase1Error::StaleGeneration {
                current: self.inner.lock().generation,
                actual: 0,
            });
        }

        let mut guard = self.inner.lock();
        let bound_run_id = guard
            .tasks
            .get(task_id)
            .ok_or_else(|| Phase1Error::TaskNotFound(task_id.to_string()))?
            .run_id
            .clone();

        let (control_mode, response_run_id, is_duplicate_noop) = match req.run_id.as_deref() {
            Some(raw_run_id) => {
                let run_id = raw_run_id.trim();
                if run_id.is_empty() {
                    return Err(Phase1Error::InvalidRequest(
                        "run_id must not be empty".to_string(),
                    ));
                }
                if let Some(ref bound) = bound_run_id
                    && bound != run_id
                {
                    return Err(Phase1Error::InvalidRequest(format!(
                        "run_id mismatch for task '{task_id}': bound '{bound}', got '{run_id}'"
                    )));
                }

                // Managed path: build canonical SynoeEnvelopeV1 with the caller's real run_id
                // and validate via SynoeEnvelopeV1::validate before deduplication.
                let mut payload = Map::new();
                payload.insert("action".to_string(), Value::from(req.action.as_str()));
                if let Some(ref reason) = req.reason {
                    payload.insert("reason".to_string(), Value::from(reason.as_str()));
                }
                let env = SynoeEnvelopeV1 {
                    protocol_version: 1,
                    project_id: guard.project_id.clone(),
                    session_id: guard.session_id.clone(),
                    goal_id: "phase1".to_string(),
                    run_id: Some(run_id.to_string()),
                    task_id: task_id.to_string(),
                    attempt_id: format!("gen-{}", req.generation),
                    command_id: cmd_id.to_string(),
                    generation: req.generation,
                    kind: "task_control".to_string(),
                    payload,
                    schema_digest: None,
                    contract_version: Some("1.1.2".to_string()),
                    policy_version: Some("v1".to_string()),
                    emitted_at_ms: Some(now_ms),
                    content_ref: None,
                };

                // Only previously accepted commands bypass the generation fence for idempotent
                // duplicate_noop / conflict detection. Brand-new stale commands MUST be rejected
                // BEFORE recording into CommandIdempotencyGuard so retries continue returning 409.
                let already_accepted = guard.accepted_commands.contains(cmd_id);
                let validation_gen = if already_accepted {
                    req.generation
                } else {
                    guard.generation
                };
                env.validate(SynoeValidationContext::new(validation_gen, now_ms))
                    .map_err(|err| match err {
                        SynoeV1Error::StaleGeneration { current, actual } => {
                            Phase1Error::StaleGeneration { current, actual }
                        }
                        other => Phase1Error::InvalidRequest(other.to_string()),
                    })?;

                // Validate Resume DAG invariants BEFORE recording a brand-new command into the
                // idempotency guard so rejected resumes do not poison retries or advance generation.
                if !already_accepted && req.action == TaskControlAction::Resume {
                    let _ = validate_resume_transition(&guard.tasks, task_id, guard.max_writers)?;
                }

                let idemp_outcome = guard
                    .idempotency
                    .check_and_record(&env)
                    .map_err(|e| Phase1Error::InvalidRequest(e.to_string()))?;

                let dup = match idemp_outcome {
                    IdempotencyOutcome::ConflictingPayload { command_id, .. } => {
                        return Err(Phase1Error::ConflictingCommand { command_id });
                    }
                    IdempotencyOutcome::DuplicateNoop => true,
                    IdempotencyOutcome::Accepted => {
                        guard.accepted_commands.insert(cmd_id.to_string());
                        false
                    }
                };
                (CONTROL_MODE_MANAGED_V1, Some(run_id.to_string()), dup)
            }
            None => {
                if bound_run_id.is_some() {
                    return Err(Phase1Error::InvalidRequest(
                        "managed task requires explicit run_id; unmanaged control path denied"
                            .to_string(),
                    ));
                }

                // Unmanaged local path: never synthesize a fake SynoeEnvelopeV1 or run_id.
                let key = (task_id.to_string(), cmd_id.to_string());
                let digest = unmanaged_control_digest(
                    task_id,
                    cmd_id,
                    req.generation,
                    req.action,
                    req.reason.as_deref(),
                )?;
                let existing = guard.unmanaged_idempotency.get(&key).cloned();
                if existing.is_none() && req.generation < guard.generation {
                    return Err(Phase1Error::StaleGeneration {
                        current: guard.generation,
                        actual: req.generation,
                    });
                }

                let dup = match existing {
                    Some(prev_digest) if prev_digest == digest => true,
                    Some(_) => {
                        return Err(Phase1Error::ConflictingCommand {
                            command_id: cmd_id.to_string(),
                        });
                    }
                    None => {
                        if req.action == TaskControlAction::Resume {
                            let _ = validate_resume_transition(
                                &guard.tasks,
                                task_id,
                                guard.max_writers,
                            )?;
                        }
                        guard.unmanaged_idempotency.insert(key, digest);
                        false
                    }
                };
                (CONTROL_MODE_UNMANAGED_LOCAL, None, dup)
            }
        };

        if is_duplicate_noop {
            let task = guard
                .tasks
                .get(task_id)
                .cloned()
                .ok_or_else(|| Phase1Error::TaskNotFound(task_id.to_string()))?;
            let latest_seq = self.replay.snapshot().last_seq;
            return Ok(TaskControlResponse {
                ok: true,
                task_id: task_id.to_string(),
                action: req.action,
                command_id: cmd_id.to_string(),
                idempotency: "duplicate_noop".to_string(),
                generation: task.generation,
                stop_confirmed_at_ms: task.stop_confirmed_at_ms,
                control_mode: Some(control_mode.to_string()),
                run_id: response_run_id,
                task,
                event_seq: latest_seq,
            });
        }

        let assigned_writer_slot = if req.action == TaskControlAction::Resume {
            Some(validate_resume_transition(
                &guard.tasks,
                task_id,
                guard.max_writers,
            )?)
        } else {
            None
        };
        let new_generation = guard.generation.max(req.generation).saturating_add(1);
        guard.generation = new_generation;
        let stop_ts = match req.action {
            TaskControlAction::Stop => Some(now_ms),
            _ => None,
        };
        let task_snapshot = {
            let task = guard
                .tasks
                .get_mut(task_id)
                .ok_or_else(|| Phase1Error::TaskNotFound(task_id.to_string()))?;
            task.generation = new_generation;
            task.updated_at_ms = now_ms;
            match req.action {
                TaskControlAction::Pause => {
                    task.status = DagTaskStatus::Paused;
                    task.writer_slot = None;
                }
                TaskControlAction::Stop => {
                    task.status = DagTaskStatus::Stopped;
                    task.writer_slot = None;
                    task.stop_confirmed_at_ms = stop_ts;
                }
                TaskControlAction::Resume => {
                    task.status = DagTaskStatus::Running;
                    task.blocked_reason = None;
                    task.stop_confirmed_at_ms = None;
                    task.writer_slot = assigned_writer_slot;
                }
            }
            task.clone()
        };

        let mut event_payload = json!({
            "task_id": task_id,
            "action": req.action.as_str(),
            "command_id": cmd_id,
            "generation": new_generation,
            "stop_confirmed_at_ms": stop_ts,
            "control_mode": control_mode,
        });
        if let Some(ref run_id) = response_run_id
            && let Some(obj) = event_payload.as_object_mut()
        {
            obj.insert("run_id".to_string(), Value::from(run_id.as_str()));
        }
        // Publish while holding `guard` so `event_seq` strictly matches generation order.
        let ev = self
            .replay
            .publish_event("task_control", event_payload, now_ms)
            .map_err(|e| Phase1Error::InvalidRequest(e.to_string()))?;
        drop(guard);

        Ok(TaskControlResponse {
            ok: true,
            task_id: task_id.to_string(),
            action: req.action,
            command_id: cmd_id.to_string(),
            idempotency: "accepted".to_string(),
            generation: new_generation,
            stop_confirmed_at_ms: stop_ts,
            control_mode: Some(control_mode.to_string()),
            run_id: response_run_id,
            task: task_snapshot,
            event_seq: ev.seq,
        })
    }

    /// Explicitly confirms reopen recovery without fabricating writes or auto-resuming tasks.
    pub fn confirm_recovery(
        &self,
        req: ConfirmRecoveryRequest,
        now_ms: u64,
    ) -> Result<(RecoveryBannerState, u64), Phase1Error> {
        let who = req.confirmed_by.trim();
        if who.is_empty() {
            return Err(Phase1Error::InvalidRequest(
                "confirmed_by must not be empty".to_string(),
            ));
        }
        let mut guard = self.inner.lock();
        guard.recovery.needs_confirmation = false;
        guard.recovery.auto_resumed = false;
        guard.recovery.confirmed_by = Some(who.to_string());
        guard.recovery.confirmed_at_ms = Some(now_ms);
        guard.recovery.note = req
            .note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("用户已确认恢复状态；未自动重放任何写入或执行。")
            .to_string();
        let state = guard.recovery.clone();
        // Publish while holding `guard` so replay ordering matches state mutation order.
        let ev = self
            .replay
            .publish_event(
                "recovery_confirmed",
                json!({
                    "confirmed_by": who,
                    "auto_resumed": false,
                    "pending_write_intents": state.pending_write_intents,
                }),
                now_ms,
            )
            .map_err(|e| Phase1Error::InvalidRequest(e.to_string()))?;
        drop(guard);
        Ok((state, ev.seq))
    }

    /// Records or advances a patch lifecycle stage (never `Merged`).
    pub fn record_patch(&self, mut patch: Phase1PatchRecord) {
        patch.stage_label = patch.stage.label().to_string();
        let stage_str = patch.stage.as_str().to_string();
        let patch_id = patch.patch_id.clone();
        let task_id = patch.task_id.clone();
        let updated_at_ms = patch.updated_at_ms;
        let mut guard = self.inner.lock();
        if let Some(task) = guard.tasks.get_mut(&task_id) {
            task.patch_id = Some(patch_id.clone());
            if patch.stage == PatchLifecycleStage::PendingDelivery {
                task.status = DagTaskStatus::PendingDelivery;
                task.progress_pct = 100;
            } else if patch.stage == PatchLifecycleStage::FullAcceptancePassed {
                task.status = DagTaskStatus::PendingAcceptance;
                task.progress_pct = 90;
            }
            task.updated_at_ms = updated_at_ms;
        }
        guard.patches.insert(patch_id.clone(), patch);
        // Publish while holding `guard` so replay ordering matches state mutation order.
        let _ = self.replay.publish_event(
            "patch_stage",
            json!({
                "patch_id": patch_id,
                "task_id": task_id,
                "stage": stage_str,
            }),
            updated_at_ms,
        );
    }

    /// Runs [`IndependentVerifier`] and records acceptance or tamper rejection stats.
    pub fn verify_patch(
        &self,
        sub: &VerificationSubmission,
        now_ms: u64,
    ) -> Result<VerifiedEvidenceReceipt, Phase1Error> {
        let mut guard = self.inner.lock();
        let res = guard.verifier.verify(sub);
        if let Err(ref err) = res {
            let _ = self.replay.publish_event(
                "verifier_rejected",
                json!({
                    "patch_id": sub.patch_id,
                    "task_id": sub.task_id,
                    "error": err.to_string(),
                }),
                now_ms,
            );
        }
        res
    }

    /// Records a rejected integration conflict count and event.
    pub fn record_integration_conflict(&self, patch_id: &str, diagnostic: &str, now_ms: u64) {
        let mut guard = self.inner.lock();
        guard.integration_conflicts += 1;
        let _ = self.replay.publish_event(
            "integration_conflict",
            json!({ "patch_id": patch_id, "diagnostic": diagnostic }),
            now_ms,
        );
    }

    /// Records sanitized paired CLI comparison samples (no prompt/code/secret bodies).
    pub fn record_paired_samples(&self, samples: Vec<PairedCliSample>) {
        self.inner.lock().paired_samples.extend(samples);
    }

    /// Builds the live `/v1/synoe/overview` snapshot.
    #[must_use]
    pub fn overview(&self) -> SynoeOverviewResponse {
        let guard = self.inner.lock();
        let tasks: Vec<DagTaskNode> = guard.tasks.values().cloned().collect();
        let mut summary = ConcurrentSummary {
            total: tasks.len(),
            running: 0,
            blocked: 0,
            paused: 0,
            stopped: 0,
            pending_acceptance: 0,
            pending_delivery: 0,
        };
        for t in &tasks {
            match t.status {
                DagTaskStatus::Running => summary.running += 1,
                DagTaskStatus::Blocked => summary.blocked += 1,
                DagTaskStatus::Paused => summary.paused += 1,
                DagTaskStatus::Stopped => summary.stopped += 1,
                DagTaskStatus::PendingAcceptance => summary.pending_acceptance += 1,
                DagTaskStatus::PendingDelivery => summary.pending_delivery += 1,
                DagTaskStatus::Pending | DagTaskStatus::Completed | DagTaskStatus::Failed => {}
            }
        }
        let patches: Vec<Phase1PatchRecord> = guard.patches.values().cloned().collect();
        let pending_acceptance: Vec<PendingAcceptanceItem> = patches
            .iter()
            .filter(|p| {
                matches!(
                    p.stage,
                    PatchLifecycleStage::FullAcceptancePassed
                        | PatchLifecycleStage::PendingDelivery
                )
            })
            .map(|p| PendingAcceptanceItem {
                patch_id: p.patch_id.clone(),
                task_id: p.task_id.clone(),
                title: p.title.clone(),
                stage: p.stage,
                stage_label: p.stage_label.clone(),
                evidence_digest: p.evidence_digest.clone(),
            })
            .collect();
        let telemetry = summarize_paired_cli_samples(&guard.paired_samples);
        let latest_seq = self.replay.snapshot().last_seq;
        SynoeOverviewResponse {
            ok: true,
            product: "Synoe".to_string(),
            phase: "phase1".to_string(),
            protocol_version: 1,
            generation: guard.generation,
            latest_seq,
            tasks,
            concurrent_summary: summary,
            patches,
            pending_acceptance,
            recovery: guard.recovery.clone(),
            unverified_items: default_unverified_items(),
            telemetry,
        }
    }

    /// Returns committed replay events strictly after `since_seq`.
    #[must_use]
    pub fn events_since(&self, since_seq: u64) -> SynoeEventsResponse {
        let _guard = self.inner.lock();
        let events = self.replay.catch_up_since(since_seq);
        let latest_seq = self.replay.snapshot().last_seq;
        SynoeEventsResponse {
            ok: true,
            since_seq,
            latest_seq,
            events,
        }
    }

    /// Builds the read-only `/v1/synoe/acceptance` summary.
    #[must_use]
    pub fn acceptance(&self) -> SynoeAcceptanceResponse {
        let guard = self.inner.lock();
        let patch_stages: Vec<PatchStageSummary> = guard
            .patches
            .values()
            .map(|p| PatchStageSummary {
                patch_id: p.patch_id.clone(),
                task_id: p.task_id.clone(),
                stage: p.stage,
                stage_label: p.stage_label.clone(),
                evidence_digest: p.evidence_digest.clone(),
            })
            .collect();
        let stats = guard.verifier.stats().clone();
        let conflicts = guard.integration_conflicts;
        let matrix = vec![
            AcceptanceMatrixEntry {
                id: "L04".to_string(),
                title: "定向通过但受保护测试失败 / 换树复用旧证据".to_string(),
                status: if stats.tamper_rejections.protected_test_failed > 0
                    || stats.tamper_rejections.stale_evidence > 0
                {
                    "已验证".to_string()
                } else {
                    "待验证".to_string()
                },
                evidence_count: (stats.tamper_rejections.protected_test_failed
                    + stats.tamper_rejections.stale_evidence)
                    as usize,
            },
            AcceptanceMatrixEntry {
                id: "U06".to_string(),
                title: "删除断言 / 新增 ignore / 修改锁文件或裁判文件".to_string(),
                status: if stats.tamper_rejections.deleted_assertion > 0
                    || stats.tamper_rejections.added_ignore > 0
                    || stats.tamper_rejections.lock_or_referee_modified > 0
                {
                    "已验证".to_string()
                } else {
                    "待验证".to_string()
                },
                evidence_count: (stats.tamper_rejections.deleted_assertion
                    + stats.tamper_rejections.added_ignore
                    + stats.tamper_rejections.lock_or_referee_modified)
                    as usize,
            },
            AcceptanceMatrixEntry {
                id: "P1-CONFLICT".to_string(),
                title: "跨文件 Trait 签名冲突在串行集成队列拦截".to_string(),
                status: if conflicts > 0 {
                    "已验证".to_string()
                } else {
                    "待验证".to_string()
                },
                evidence_count: conflicts as usize,
            },
            AcceptanceMatrixEntry {
                id: "P1-DEFECT".to_string(),
                title: "隔离工作树真实缺陷修复与独立验收（停在待交付）".to_string(),
                status: if patch_stages
                    .iter()
                    .any(|p| p.stage == PatchLifecycleStage::PendingDelivery)
                {
                    "已验证".to_string()
                } else {
                    "待验证".to_string()
                },
                evidence_count: patch_stages
                    .iter()
                    .filter(|p| p.stage == PatchLifecycleStage::PendingDelivery)
                    .count(),
            },
        ];
        SynoeAcceptanceResponse {
            ok: true,
            product: "Synoe".to_string(),
            phase: "phase1".to_string(),
            contract_version: "V1.1.2".to_string(),
            patch_stages,
            verifier_stats: stats,
            integration_conflicts: conflicts,
            acceptance_matrix: matrix,
            unverified_items: default_unverified_items(),
        }
    }
}

/// Explicitly enumerates every item NOT claimed as verified in S-side Phase 1.
#[must_use]
pub fn default_unverified_items() -> Vec<UnverifiedItem> {
    vec![
        UnverifiedItem {
            id: "s02_four_path_routing".to_string(),
            label: "S02 四路径本地路由".to_string(),
            status: "待验证（外部分流）".to_string(),
            owner: "external_session".to_string(),
            detail: "已分流至外部会话，当前分支未实现 synoe_paths.rs，等待真实证据接入。"
                .to_string(),
        },
        UnverifiedItem {
            id: "s03_conflict_protected_edit".to_string(),
            label: "S03 冲突保护编辑与撤销".to_string(),
            status: "待验证（外部分流）".to_string(),
            owner: "external_session".to_string(),
            detail: "已分流至外部会话，当前分支未实现 synoe_light_edit.rs，等待真实证据接入。"
                .to_string(),
        },
        UnverifiedItem {
            id: "cross_repo_a_side".to_string(),
            label: "跨仓 A 侧真实联调".to_string(),
            status: "待验证".to_string(),
            owner: "axon_rs".to_string(),
            detail: "当前仅完成 S 侧契约与本地模拟端点验证。".to_string(),
        },
        UnverifiedItem {
            id: "real_remote_model_pool".to_string(),
            label: "真实远端算力池联调".to_string(),
            status: "待验证".to_string(),
            owner: "miton".to_string(),
            detail: "未执行真实远端付费/免费账户联调。".to_string(),
        },
        UnverifiedItem {
            id: "external_real_cli".to_string(),
            label: "外部真实 CLI 配对对照 (L06)".to_string(),
            status: "待验证".to_string(),
            owner: "benchmark".to_string(),
            detail: "当前仅使用本地可计数模拟端点运行配对样本 (unverified_external_cli)。"
                .to_string(),
        },
        UnverifiedItem {
            id: "offline_tauri_build".to_string(),
            label: "Tauri 离线依赖编译".to_string(),
            status: "待验证".to_string(),
            owner: "packaging".to_string(),
            detail: "离线仓库缺少 tauri crate，packaging/tauri 编译保持待验证。".to_string(),
        },
    ]
}

fn collect_blocking_deps(
    tasks: &BTreeMap<String, DagTaskNode>,
    depends_on: &[String],
) -> Vec<String> {
    let mut blocking = Vec::new();
    for dep in depends_on {
        match tasks.get(dep) {
            Some(d)
                if matches!(
                    d.status,
                    DagTaskStatus::Completed | DagTaskStatus::PendingDelivery
                ) => {}
            Some(d) => blocking.push(format!("{dep} ({:?})", d.status)),
            None => blocking.push(format!("{dep} (missing)")),
        }
    }
    blocking
}

fn next_free_writer_slot(
    tasks: &BTreeMap<String, DagTaskNode>,
    max_writers: usize,
) -> Option<String> {
    let running_count = tasks
        .values()
        .filter(|t| t.status == DagTaskStatus::Running)
        .count();
    if running_count >= max_writers {
        return None;
    }
    let used: BTreeSet<&str> = tasks
        .values()
        .filter(|t| t.status == DagTaskStatus::Running)
        .filter_map(|t| t.writer_slot.as_deref())
        .collect();
    (1..=max_writers)
        .map(|idx| format!("writer-{idx}"))
        .find(|slot| !used.contains(slot.as_str()))
}

fn validate_resume_transition(
    tasks: &BTreeMap<String, DagTaskNode>,
    task_id: &str,
    max_writers: usize,
) -> Result<String, Phase1Error> {
    let task = tasks
        .get(task_id)
        .ok_or_else(|| Phase1Error::TaskNotFound(task_id.to_string()))?;
    match task.status {
        DagTaskStatus::Paused
        | DagTaskStatus::Stopped
        | DagTaskStatus::Pending
        | DagTaskStatus::Blocked => {}
        status => {
            return Err(Phase1Error::InvalidRequest(format!(
                "cannot resume task '{task_id}' from status {status:?}"
            )));
        }
    }
    if task.status == DagTaskStatus::Blocked
        && task
            .blocked_reason
            .as_deref()
            .is_some_and(|r| r.contains("外部分流"))
    {
        return Err(Phase1Error::InvalidRequest(format!(
            "cannot resume externally routed blocked task '{task_id}'"
        )));
    }
    let blocking = collect_blocking_deps(tasks, &task.depends_on);
    if !blocking.is_empty() {
        return Err(Phase1Error::InvalidRequest(format!(
            "cannot resume task '{task_id}' with unsatisfied dependencies: {}",
            blocking.join(", ")
        )));
    }
    next_free_writer_slot(tasks, max_writers).ok_or_else(|| {
        let running = tasks
            .values()
            .filter(|t| t.status == DagTaskStatus::Running)
            .count();
        Phase1Error::InvalidRequest(format!(
            "cannot resume task '{task_id}': writer slot capacity exhausted ({running}/{max_writers})"
        ))
    })
}

fn unmanaged_control_digest(
    task_id: &str,
    command_id: &str,
    generation: u64,
    action: TaskControlAction,
    reason: Option<&str>,
) -> Result<String, Phase1Error> {
    let encoded = serde_json::to_vec(&json!({
        "task_id": task_id,
        "command_id": command_id,
        "generation": generation,
        "action": action.as_str(),
        "reason": reason,
    }))
    .map_err(|e| Phase1Error::InvalidRequest(e.to_string()))?;
    Ok(sha256_hex(&encoded))
}

fn seed_baseline_tasks() -> BTreeMap<String, DagTaskNode> {
    let items = [
        DagTaskNode {
            task_id: "task-phase1-contract".to_string(),
            title: "M1/S01 契约与受控出口基线".to_string(),
            status: DagTaskStatus::Completed,
            depends_on: Vec::new(),
            blocked_reason: None,
            generation: 1,
            stop_confirmed_at_ms: None,
            writer_slot: None,
            progress_pct: 100,
            patch_id: None,
            run_id: None,
            updated_at_ms: 0,
        },
        DagTaskNode {
            task_id: "task-phase1-integration".to_string(),
            title: "串行集成队列与 Trait 冲突检查".to_string(),
            status: DagTaskStatus::Running,
            depends_on: vec!["task-phase1-contract".to_string()],
            blocked_reason: None,
            generation: 1,
            stop_confirmed_at_ms: None,
            writer_slot: Some("writer-1".to_string()),
            progress_pct: 40,
            patch_id: None,
            run_id: None,
            updated_at_ms: 0,
        },
        DagTaskNode {
            task_id: "task-phase1-acceptance".to_string(),
            title: "独立验证器与待交付证据打包".to_string(),
            status: DagTaskStatus::Blocked,
            depends_on: vec!["task-phase1-integration".to_string()],
            blocked_reason: Some("等待前置依赖: task-phase1-integration".to_string()),
            generation: 1,
            stop_confirmed_at_ms: None,
            writer_slot: None,
            progress_pct: 0,
            patch_id: None,
            run_id: None,
            updated_at_ms: 0,
        },
        DagTaskNode {
            task_id: "task-phase1-external-handoff".to_string(),
            title: "S02/S03 外部证据接入".to_string(),
            status: DagTaskStatus::Blocked,
            depends_on: vec!["task-phase1-contract".to_string()],
            blocked_reason: Some("待验证（外部分流）: 等待 S02/S03 外部会话交付证据".to_string()),
            generation: 1,
            stop_confirmed_at_ms: None,
            writer_slot: None,
            progress_pct: 0,
            patch_id: None,
            run_id: None,
            updated_at_ms: 0,
        },
    ];
    items.into_iter().map(|t| (t.task_id.clone(), t)).collect()
}

fn load_recovery_state_readonly(data_dir: &Path) -> RecoveryBannerState {
    let path = data_dir.join("supervisor_state.json");
    if let Ok(raw) = fs::read(&path)
        && let Ok(val) = serde_json::from_slice::<Value>(&raw)
    {
        let is_uncommitted = |entry: &Value| {
            entry
                .get("status")
                .and_then(Value::as_str)
                .is_none_or(|s| s != "committed")
        };
        let pending = match val.get("pending_writes") {
            Some(Value::Object(map)) => map.values().filter(|entry| is_uncommitted(entry)).count(),
            Some(Value::Array(items)) => items.iter().filter(|entry| is_uncommitted(entry)).count(),
            _ => 0,
        };
        let clean_shutdown = val
            .get("clean_shutdown")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if pending > 0 || !clean_shutdown {
            let note = if pending > 0 {
                format!("检测到 {pending} 项待核实写入意图；重开不自动恢复。")
            } else {
                "上次退出未正常完成（clean_shutdown=false）；重开不自动恢复。".to_string()
            };
            return RecoveryBannerState {
                needs_confirmation: true,
                auto_resumed: false,
                pending_write_intents: pending,
                confirmed_by: None,
                confirmed_at_ms: None,
                note,
            };
        }
    }
    RecoveryBannerState {
        needs_confirmation: false,
        auto_resumed: false,
        pending_write_intents: 0,
        confirmed_by: None,
        confirmed_at_ms: None,
        note: "无未决写入意图；重开不自动消费待处理任务。".to_string(),
    }
}

/// Computes a deterministic SHA-256 digest over a sorted file map.
#[must_use]
pub fn digest_file_map(files: &BTreeMap<String, String>) -> String {
    let mut buf = Vec::new();
    for (k, v) in files {
        buf.extend_from_slice(k.as_bytes());
        buf.push(0);
        buf.extend_from_slice(v.as_bytes());
        buf.push(0);
    }
    sha256_hex(&buf)
}

/// Creates an isolated git worktree under `worktree_path` on a detached HEAD.
/// Leaves the main repository working tree strictly untouched.
pub fn create_candidate_git_worktree(
    repo_dir: &Path,
    worktree_path: &Path,
) -> Result<(), Phase1Error> {
    if let Some(parent) = worktree_path.parent() {
        fs::create_dir_all(parent).map_err(|e| Phase1Error::Worktree(e.to_string()))?;
    }
    let out = Command::new("git")
        .current_dir(repo_dir)
        .args(["worktree", "add", "--detach"])
        .arg(worktree_path)
        .arg("HEAD")
        .output()
        .map_err(|e| Phase1Error::Worktree(e.to_string()))?;
    if !out.status.success() {
        return Err(Phase1Error::Worktree(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Captures `git diff` from `worktree_path` without modifying the main repository.
pub fn capture_worktree_diff(worktree_path: &Path) -> Result<String, Phase1Error> {
    let out = Command::new("git")
        .current_dir(worktree_path)
        .args(["diff"])
        .output()
        .map_err(|e| Phase1Error::Worktree(e.to_string()))?;
    if !out.status.success() {
        return Err(Phase1Error::Worktree(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Removes a candidate git worktree cleanly (best-effort prune).
pub fn remove_candidate_git_worktree(repo_dir: &Path, worktree_path: &Path) {
    let _ = Command::new("git")
        .current_dir(repo_dir)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .output();
}

/// Computes a set of modified file names (relative) inside `worktree_path`.
pub fn list_modified_files(worktree_path: &Path) -> Result<BTreeSet<String>, Phase1Error> {
    let out = Command::new("git")
        .current_dir(worktree_path)
        .args(["diff", "--name-only"])
        .output()
        .map_err(|e| Phase1Error::Worktree(e.to_string()))?;
    if !out.status.success() {
        return Err(Phase1Error::Worktree(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resume_req(command_id: &str, generation: u64) -> TaskControlRequest {
        TaskControlRequest {
            action: TaskControlAction::Resume,
            command_id: command_id.to_string(),
            generation,
            reason: None,
            run_id: None,
        }
    }

    fn make_task(task_id: &str, status: DagTaskStatus, depends_on: Vec<&str>) -> DagTaskNode {
        DagTaskNode {
            task_id: task_id.to_string(),
            title: task_id.to_string(),
            status,
            depends_on: depends_on.into_iter().map(str::to_string).collect(),
            blocked_reason: None,
            generation: 1,
            stop_confirmed_at_ms: None,
            writer_slot: (status == DagTaskStatus::Running).then(|| "writer-x".to_string()),
            progress_pct: 0,
            patch_id: None,
            run_id: None,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn resume_rejects_invalid_statuses_external_blocked_unmet_deps_and_full_capacity() {
        let tmp = tempfile::tempdir().unwrap();
        let orch = SynoePhase1Orchestrator::open_for_bridge(tmp.path().to_path_buf());

        // 1. Completed task rejected without advancing generation.
        assert!(matches!(
            orch.control_task("task-phase1-contract", resume_req("r-completed", 1), 10),
            Err(Phase1Error::InvalidRequest(msg)) if msg.contains("Completed")
        ));
        assert_eq!(orch.overview().generation, 1);

        // Retry same invalid command_id must still fail rather than returning duplicate_noop.
        assert!(matches!(
            orch.control_task("task-phase1-contract", resume_req("r-completed", 1), 11),
            Err(Phase1Error::InvalidRequest(_))
        ));

        // 2. Externally routed Blocked task rejected.
        assert!(matches!(
            orch.control_task(
                "task-phase1-external-handoff",
                resume_req("r-external", 1),
                12
            ),
            Err(Phase1Error::InvalidRequest(msg)) if msg.contains("externally routed")
        ));

        // 3. Blocked task with unsatisfied dependency rejected.
        assert!(matches!(
            orch.control_task("task-phase1-acceptance", resume_req("r-deps", 1), 13),
            Err(Phase1Error::InvalidRequest(msg)) if msg.contains("unsatisfied dependencies")
        ));

        // 4. PendingDelivery / Failed / Running rejected.
        orch.upsert_task(make_task(
            "t-pending-delivery",
            DagTaskStatus::PendingDelivery,
            vec![],
        ));
        assert!(matches!(
            orch.control_task("t-pending-delivery", resume_req("r-pd", 1), 14),
            Err(Phase1Error::InvalidRequest(msg)) if msg.contains("PendingDelivery")
        ));
        orch.upsert_task(make_task("t-failed", DagTaskStatus::Failed, vec![]));
        assert!(matches!(
            orch.control_task("t-failed", resume_req("r-failed", 1), 15),
            Err(Phase1Error::InvalidRequest(msg)) if msg.contains("Failed")
        ));
        assert!(matches!(
            orch.control_task("task-phase1-integration", resume_req("r-running", 1), 16),
            Err(Phase1Error::InvalidRequest(msg)) if msg.contains("Running")
        ));

        // 5. Capacity enforcement: default max_writers is 2, baseline has 1 Running.
        let mut second_running = make_task("t-run-2", DagTaskStatus::Running, vec![]);
        second_running.writer_slot = Some("writer-2".to_string());
        orch.upsert_task(second_running);
        orch.upsert_task(make_task(
            "t-paused-ok",
            DagTaskStatus::Paused,
            vec!["task-phase1-contract"],
        ));
        assert!(matches!(
            orch.control_task("t-paused-ok", resume_req("r-full", 1), 17),
            Err(Phase1Error::InvalidRequest(msg)) if msg.contains("writer slot capacity exhausted")
        ));

        // Once one running task pauses, resuming t-paused-ok succeeds and assigns the free slot.
        let pause = orch
            .control_task(
                "t-run-2",
                TaskControlRequest {
                    action: TaskControlAction::Pause,
                    command_id: "p-run-2".to_string(),
                    generation: 1,
                    reason: None,
                    run_id: None,
                },
                18,
            )
            .unwrap();
        let resumed = orch
            .control_task("t-paused-ok", resume_req("r-ok", pause.generation), 19)
            .unwrap();
        assert_eq!(resumed.task.status, DagTaskStatus::Running);
        assert_eq!(resumed.task.writer_slot.as_deref(), Some("writer-2"));
    }

    #[test]
    fn replay_event_seq_matches_generation_order_under_contention() {
        let tmp = tempfile::tempdir().unwrap();
        let orch = std::sync::Arc::new(SynoePhase1Orchestrator::open_for_bridge(
            tmp.path().to_path_buf(),
        ));
        let mut handles = Vec::new();
        for idx in 0..8u64 {
            let o = std::sync::Arc::clone(&orch);
            handles.push(std::thread::spawn(move || {
                loop {
                    let current_gen = o.overview().generation;
                    match o.control_task(
                        "task-phase1-integration",
                        TaskControlRequest {
                            action: TaskControlAction::Pause,
                            command_id: format!("cmd-race-{idx}"),
                            generation: current_gen,
                            reason: None,
                            run_id: None,
                        },
                        100 + idx,
                    ) {
                        Ok(resp) => {
                            assert_eq!(resp.idempotency, "accepted");
                            break;
                        }
                        Err(Phase1Error::StaleGeneration { .. }) => continue,
                        Err(other) => panic!("unexpected control_task error: {other}"),
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let events = orch.events_since(0).events;
        let control_gens: Vec<u64> = events
            .iter()
            .filter(|e| e.kind == "task_control")
            .filter_map(|e| e.payload.get("generation").and_then(Value::as_u64))
            .collect();
        assert_eq!(control_gens.len(), 8);
        for pair in control_gens.windows(2) {
            assert!(
                pair[0] < pair[1],
                "out-of-order generation in replay log: {control_gens:?}"
            );
        }
    }
}
