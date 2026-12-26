use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::AxonEngineStatus;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmWorkerState {
    Running,
    Queued,
    Completed,
    NeedsHuman,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmSlotProjection {
    pub slot_id: String,
    pub tier: String,
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmWorkerProjection {
    pub job_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    pub state: SwarmWorkerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmProjection {
    pub online: bool,
    pub captured_at_ms: u64,
    pub effective_writer_concurrency: usize,
    pub effective_global_concurrency: usize,
    pub running_jobs: usize,
    pub queued_jobs: usize,
    pub free_writer_idle: usize,
    pub free_readonly_idle: usize,
    pub needs_human_count: usize,
    pub stopped_count: usize,
    #[serde(default)]
    pub slots: Vec<SwarmSlotProjection>,
    #[serde(default)]
    pub workers: Vec<SwarmWorkerProjection>,
}

/// Human intervention takes precedence over cancellation and generic failure.
pub fn classify_swarm_worker_state(
    status: &str,
    block_reason: Option<&str>,
    error: Option<&str>,
) -> (SwarmWorkerState, Option<String>) {
    use SwarmWorkerState::*;

    let reason = [block_reason, error]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty());
    let state = status.trim().to_ascii_lowercase();
    let details = format!(
        "{} {}",
        block_reason.unwrap_or_default(),
        error.unwrap_or_default()
    )
    .to_ascii_lowercase();
    let contains = |text: &str, words: &[&str]| words.iter().any(|word| text.contains(word));
    let human_states = ["needs_human", "blocked", "awaiting_human", "approval"];
    let human_reasons = [
        "needs_human",
        "blocked",
        "approval",
        "conflict",
        "permission",
        "paid_tier",
        "manual",
    ];
    if contains(&state, &human_states) || contains(&details, &human_reasons) {
        return (NeedsHuman, Some(reason.unwrap_or(status.trim()).to_owned()));
    }
    let stops = [
        "stopped",
        "cancelled",
        "canceled",
        "aborted",
        "terminated",
        "paused",
        "killed",
    ];
    if contains(&state, &stops)
        || contains(&details, &["cancel", "user stop", "user_stop", "user-stop"])
        || (details.contains("user") && contains(&details, &stops))
    {
        return (Stopped, reason.map(str::to_owned));
    }
    match state.as_str() {
        "running" | "active" | "in_progress" => (Running, None),
        "queued" | "pending" => (Queued, None),
        "completed" | "succeeded" | "done" => (Completed, None),
        _ => (Failed, reason.map(str::to_owned)),
    }
}

pub(crate) fn swarm_text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value[*key].as_str().filter(|s| !s.is_empty()))
}

pub(crate) fn swarm_job_id(job: &Value) -> Option<&str> {
    swarm_text(job, &["jobId", "job_id", "id"])
}

fn swarm_diff_summary(job: &Value) -> Option<String> {
    let tree = &job["worktree"];
    let brief = &tree["diffBrief"];
    if brief.is_object() {
        let added = brief["totalAdded"].as_u64().unwrap_or_default();
        let removed = brief["totalRemoved"].as_u64().unwrap_or_default();
        let files = brief["files"].as_array().map_or(0, Vec::len);
        return Some(format!("+{added} -{removed} ({files} files)"));
    }
    tree["changedFiles"]
        .as_array()
        .map(|files| format!("{} files", files.len()))
        .or_else(|| swarm_text(job, &["diffSummary", "diff_summary"]).map(str::to_owned))
}

pub(crate) fn project_worker(job: &Value, id: &str, active: bool) -> SwarmWorkerProjection {
    let status =
        swarm_text(job, &["status", "state"]).unwrap_or(if active { "running" } else { "" });
    let (state, block_reason) = classify_swarm_worker_state(
        status,
        swarm_text(job, &["blockReason", "block_reason", "reason"]),
        job["error"].as_str(),
    );
    let owned_files = job["ownedFiles"]
        .as_array()
        .or_else(|| job["owned_files"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    SwarmWorkerProjection {
        job_id: id.to_owned(),
        role: job["role"].as_str().unwrap_or("unknown").to_owned(),
        slot_id: swarm_text(job, &["slotId", "slot_id"]).map(str::to_owned),
        state,
        block_reason,
        worktree_path: job["worktree"]["worktreePath"]
            .as_str()
            .or_else(|| swarm_text(job, &["worktreePath", "worktree_path"]))
            .map(str::to_owned),
        owned_files,
        diff_summary: swarm_diff_summary(job),
        elapsed_ms: job["elapsedMs"]
            .as_u64()
            .or_else(|| job["elapsed_ms"].as_u64()),
    }
}

/// Combine pool capacity and occupancy with the more detailed job records.
pub fn project_swarm_state(
    status: &AxonEngineStatus,
    jobs_payload: &Value,
    captured_at_ms: u64,
) -> SwarmProjection {
    let pool = &status.pool;
    let metric = |key: &str, fallback| {
        pool["summary"][key]
            .as_u64()
            .or_else(|| pool[key].as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(fallback)
    };
    let active = &pool["activeJobs"];
    let occupied: HashMap<_, _> = active
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|job| Some((swarm_text(job, &["slotId", "slot_id"])?, swarm_job_id(job)?)))
        .collect();
    let ready = &pool["readySlots"];
    let mut slots = Vec::new();
    let mut seen_slots = HashSet::new();
    for (tier, list) in [
        ("free_writer", &ready["writer"]),
        ("free_readonly", &ready["readonly"]),
        ("paid", &ready["paid"]),
        ("degraded", &pool["degradedSlots"]),
    ] {
        for slot in list.as_array().into_iter().flatten() {
            let id = slot
                .as_str()
                .or_else(|| swarm_text(slot, &["slotId", "slot_id", "id"]));
            let Some(id) = id else { continue };
            let active_job_id = occupied.get(id).copied().map(str::to_owned);
            seen_slots.insert(id.to_owned());
            slots.push(SwarmSlotProjection {
                slot_id: id.to_owned(),
                tier: tier.to_owned(),
                busy: active_job_id.is_some(),
                active_job_id,
            });
        }
    }
    if slots.is_empty() {
        for acct in pool["cliAccounts"].as_array().into_iter().flatten() {
            let Some(account) = acct["account"].as_str() else {
                continue;
            };
            let id = format!("cli:{account}");
            if seen_slots.insert(id.clone()) {
                let in_flight = acct["inFlight"].as_u64().unwrap_or(0);
                let tier = if acct["writerCapable"].as_bool() == Some(true) {
                    "free_writer"
                } else {
                    "free_readonly"
                };
                slots.push(SwarmSlotProjection {
                    slot_id: id,
                    tier: tier.to_owned(),
                    busy: in_flight > 0,
                    active_job_id: None,
                });
            }
        }
        for ranked in pool["onlineRouting"]["ranked"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let Some(id) = ranked["slotId"].as_str() else {
                continue;
            };
            if seen_slots.insert(id.to_owned()) {
                let tier = if ranked["action"].as_str() == Some("demoted") {
                    "degraded"
                } else {
                    ranked["costTier"].as_str().unwrap_or("free_pool")
                };
                let active_job_id = occupied.get(id).copied().map(str::to_owned);
                slots.push(SwarmSlotProjection {
                    slot_id: id.to_owned(),
                    tier: tier.to_owned(),
                    busy: active_job_id.is_some(),
                    active_job_id,
                });
            }
        }
    }

    let mut seen = HashSet::new();
    let mut workers = Vec::new();
    for (list, is_active) in [
        (jobs_payload, false),
        (&jobs_payload["active"], true),
        (&jobs_payload["recent"], false),
        (&jobs_payload["jobs"], false),
        (active, true),
    ] {
        for job in list.as_array().into_iter().flatten() {
            let Some(id) = swarm_job_id(job) else {
                continue;
            };
            if seen.insert(id) {
                workers.push(project_worker(job, id, is_active));
            }
        }
    }
    let count = |state| {
        workers
            .iter()
            .filter(|worker| worker.state == state)
            .count()
    };
    SwarmProjection {
        online: status.ok,
        captured_at_ms,
        effective_writer_concurrency: metric(
            "effectiveWriterConcurrency",
            pool["maxWriterConcurrency"]
                .as_u64()
                .or_else(|| pool["maxGlobalConcurrency"].as_u64().map(|g| g / 2))
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(status.free_writer_idle),
        ),
        effective_global_concurrency: metric(
            "effectiveGlobalConcurrency",
            pool["maxGlobalConcurrency"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
        ),
        running_jobs: metric("runningJobs", status.running_jobs),
        queued_jobs: metric("queuedJobs", status.queued_jobs),
        free_writer_idle: metric("freeWriterIdle", status.free_writer_idle),
        free_readonly_idle: metric("freeReadonlyIdle", status.free_readonly_idle),
        needs_human_count: count(SwarmWorkerState::NeedsHuman),
        stopped_count: count(SwarmWorkerState::Stopped),
        slots,
        workers,
    }
}
