//! Persisted state structures for `<data_dir>/synoe_master/state.json`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::synoe_master::inbox_parse::QuarantinedInboxItem;
use crate::synoe_master::types::{MasterRunRecord, NotificationRecord};

/// Single-writer controller lease held for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLease {
    pub owner_id: String,
    pub epoch: u64,
    pub acquired_at_sec: u64,
}

/// Idempotency table entry mapping `idempotency_key` to canonical request digest and `run_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitIdempotencyEntry {
    pub request_sha256: String,
    pub run_id: String,
}

/// Deduplication ledger entry persisted atomically with late receipt accounting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciledReceiptEntry {
    pub payload_sha256: String,
    pub tokens_delta: u64,
    pub cost_micros_delta: u64,
    pub evidence_ref: Option<String>,
    pub reconciled_at_sec: u64,
}

/// Top-level persisted state written to `<data_dir>/synoe_master/state.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MasterPersistedState {
    pub schema_version: u32,
    pub runs: BTreeMap<String, MasterRunRecord>,
    pub active_goal_chains: BTreeMap<String, String>,
    pub leases: BTreeMap<String, RunLease>,
    pub external_run_id_map: BTreeMap<String, String>,
    pub submit_idempotency: BTreeMap<String, SubmitIdempotencyEntry>,
    #[serde(default)]
    pub reconciled_receipts: BTreeMap<String, ReconciledReceiptEntry>,
    pub inbox_cursor: u64,
    #[serde(default)]
    pub inbox_cursors: BTreeMap<String, u64>,
    pub watch_cursors: BTreeMap<String, u64>,
    pub notifications: Vec<NotificationRecord>,
    pub notified_dedup_keys: BTreeSet<String>,
    #[serde(default)]
    pub quarantined_inbox_items: Vec<QuarantinedInboxItem>,
    pub clean_shutdown: bool,
    pub reopen_readonly: bool,
    pub reopen_reason: Option<String>,
}

impl Default for MasterPersistedState {
    fn default() -> Self {
        Self {
            schema_version: 1,
            runs: BTreeMap::new(),
            active_goal_chains: BTreeMap::new(),
            leases: BTreeMap::new(),
            external_run_id_map: BTreeMap::new(),
            submit_idempotency: BTreeMap::new(),
            reconciled_receipts: BTreeMap::new(),
            inbox_cursor: 0,
            inbox_cursors: BTreeMap::new(),
            watch_cursors: BTreeMap::new(),
            notifications: Vec::new(),
            notified_dedup_keys: BTreeSet::new(),
            quarantined_inbox_items: Vec::new(),
            clean_shutdown: true,
            reopen_readonly: false,
            reopen_reason: None,
        }
    }
}

/// Builds the single-active-chain key for `(project, goal_id)`.
#[must_use]
pub fn goal_chain_key(project: &str, goal_id: &str) -> String {
    format!("{project}::{goal_id}")
}
