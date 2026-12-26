use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::{
    AxonEngineStatus, DegradedSlotEntry, ExcludedSlotRecommendation, LocalCoprocessorSelection,
    ScoredSlotCandidate, SlotCircuitState, SlotHealthProfile, SlotHealthRoutingDecision,
};

/// Minimum profile sample count before automatic low-success/high-timeout exclusion applies.
pub const MIN_PROFILE_SAMPLES_FOR_EXCLUSION: u64 = 5;

/// Minimum empirical success rate required for a sampled slot to stay healthy.
pub const MIN_HEALTHY_SUCCESS_RATE: f64 = 0.35;

/// Maximum empirical timeout rate allowed for a sampled slot to stay healthy.
pub const MAX_HEALTHY_TIMEOUT_RATE: f64 = 0.40;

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

fn sanitize_unit_rate(raw: f64, nan_fallback: f64) -> f64 {
    if !raw.is_finite() {
        return nan_fallback;
    }
    raw.clamp(0.0, 1.0)
}

/// Parses empirical slot health profiles from `status.pool.slotProfiles` (or `slot_profiles`).
#[must_use]
pub fn parse_slot_health_profiles(status: &AxonEngineStatus) -> Vec<SlotHealthProfile> {
    let arr = status.pool["slotProfiles"]
        .as_array()
        .or_else(|| status.pool["slot_profiles"].as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(slot_id) = swarm_text(item, &["slotId", "slot_id", "id"]) else {
            continue;
        };
        let task_profile = swarm_text(item, &["taskProfile", "task_profile"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let samples = item["samples"].as_u64().unwrap_or(0);
        let success_rate = item["successRate"]
            .as_f64()
            .or_else(|| item["success_rate"].as_f64())
            .map_or(0.0, |v| sanitize_unit_rate(v, 0.0));
        let timeout_rate = item["timeoutRate"]
            .as_f64()
            .or_else(|| item["timeout_rate"].as_f64())
            .map_or(0.0, |v| sanitize_unit_rate(v, 1.0));
        let p50_ms = item["p50Ms"]
            .as_u64()
            .or_else(|| item["p50_ms"].as_u64())
            .unwrap_or(0);
        let p95_ms = item["p95Ms"]
            .as_u64()
            .or_else(|| item["p95_ms"].as_u64())
            .unwrap_or(p50_ms);
        out.push(SlotHealthProfile {
            slot_id: slot_id.trim().to_string(),
            task_profile,
            samples,
            success_rate,
            timeout_rate,
            p50_ms,
            p95_ms,
        });
    }
    out
}

/// Parses circuit-degraded slot entries from `status.pool.degradedSlots` (or `degraded_slots`).
#[must_use]
pub fn parse_degraded_slots(status: &AxonEngineStatus) -> Vec<DegradedSlotEntry> {
    let arr = status.pool["degradedSlots"]
        .as_array()
        .or_else(|| status.pool["degraded_slots"].as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(id) = item.as_str() {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                out.push(DegradedSlotEntry {
                    slot_id: trimmed.to_string(),
                    state: SlotCircuitState::Open,
                    reason: Some("listed in degradedSlots".to_string()),
                });
            }
            continue;
        }
        let Some(slot_id) = swarm_text(item, &["slotId", "slot_id", "id"]) else {
            continue;
        };
        let state_raw = swarm_text(item, &["state", "circuitState", "circuit_state", "status"]);
        let state = state_raw.map_or(SlotCircuitState::Open, SlotCircuitState::from_wire);
        let reason = swarm_text(item, &["reason", "detail", "message"]).map(str::to_string);
        out.push(DegradedSlotEntry {
            slot_id: slot_id.trim().to_string(),
            state,
            reason,
        });
    }
    out
}

fn slot_entry_id(entry: &Value) -> Option<&str> {
    entry
        .as_str()
        .or_else(|| swarm_text(entry, &["slotId", "slot_id", "id"]))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn slot_entry_is_lan_or_local(slot_id: &str, entry: Option<&Value>) -> bool {
    if let Some(val) = entry {
        if val["local"].as_bool() == Some(true)
            || val["isLocal"].as_bool() == Some(true)
            || val["is_local"].as_bool() == Some(true)
            || val["lan"].as_bool() == Some(true)
            || val["isLan"].as_bool() == Some(true)
            || val["is_lan"].as_bool() == Some(true)
        {
            return true;
        }
        for key in ["locality", "provider", "tier", "kind"] {
            if let Some(s) = val[key].as_str() {
                let low = s.trim().to_ascii_lowercase();
                if matches!(
                    low.as_str(),
                    "lan" | "local" | "lan_free" | "ollama" | "lmstudio" | "mlx" | "llama.cpp"
                ) || low.starts_with("lan-")
                    || low.starts_with("lan_")
                    || low.starts_with("local-")
                    || low.starts_with("local_")
                {
                    return true;
                }
            }
        }
    }
    let lower = slot_id.trim().to_ascii_lowercase();
    [
        "lan-",
        "lan_",
        "local-",
        "local_",
        "ollama",
        "lmstudio",
        "mlx-",
        "llama.cpp",
        "vllm-local",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn aggregate_profiles(slot_id: &str, profiles: &[&SlotHealthProfile]) -> Option<SlotHealthProfile> {
    if profiles.is_empty() {
        return None;
    }
    if profiles.len() == 1 {
        return Some((*profiles[0]).clone());
    }
    let mut total_samples: u64 = 0;
    let mut weighted_success = 0.0f64;
    let mut weighted_timeout = 0.0f64;
    let mut weighted_p50 = 0.0f64;
    let mut max_p95: u64 = 0;

    for p in profiles {
        let w = if p.samples > 0 { p.samples } else { 1 };
        total_samples = total_samples.saturating_add(p.samples);
        weighted_success += sanitize_unit_rate(p.success_rate, 0.0) * w as f64;
        weighted_timeout += sanitize_unit_rate(p.timeout_rate, 1.0) * w as f64;
        weighted_p50 += p.p50_ms as f64 * w as f64;
        max_p95 = max_p95.max(p.p95_ms);
    }
    let denom = profiles
        .iter()
        .map(|p| if p.samples > 0 { p.samples } else { 1 })
        .sum::<u64>()
        .max(1) as f64;
    Some(SlotHealthProfile {
        slot_id: slot_id.to_string(),
        task_profile: "aggregate".to_string(),
        samples: total_samples,
        success_rate: (weighted_success / denom).clamp(0.0, 1.0),
        timeout_rate: (weighted_timeout / denom).clamp(0.0, 1.0),
        p50_ms: (weighted_p50 / denom).round().max(0.0) as u64,
        p95_ms: max_p95,
    })
}

fn match_slot_profile(
    slot_id: &str,
    profiles: &[SlotHealthProfile],
    task_profile: Option<&str>,
) -> Option<SlotHealthProfile> {
    let slot_profiles: Vec<&SlotHealthProfile> =
        profiles.iter().filter(|p| p.slot_id == slot_id).collect();
    if slot_profiles.is_empty() {
        return None;
    }
    let normalized_tp = task_profile
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if let Some(tp) = normalized_tp {
        if let Some(exact) = slot_profiles
            .iter()
            .find(|p| p.task_profile.trim().eq_ignore_ascii_case(&tp))
        {
            return Some((*exact).clone());
        }
        if let Some(generic) = slot_profiles.iter().find(|p| {
            let k = p.task_profile.trim().to_ascii_lowercase();
            k.is_empty() || k == "default" || k == "*"
        }) {
            return Some((*generic).clone());
        }
        return None;
    }
    aggregate_profiles(slot_id, &slot_profiles)
}

fn score_slot_candidate(
    profile: Option<&SlotHealthProfile>,
    circuit: Option<SlotCircuitState>,
) -> f64 {
    let base = match profile {
        Some(p) if p.samples > 0 => {
            let sr = sanitize_unit_rate(p.success_rate, 0.0);
            let tr = sanitize_unit_rate(p.timeout_rate, 1.0);
            sr * 100.0
                - tr * 80.0
                - (p.p95_ms.min(60_000) as f64 / 60_000.0) * 15.0
                - (p.p50_ms.min(30_000) as f64 / 30_000.0) * 5.0
                + (p.samples.min(20) as f64 / 20.0) * 5.0
        }
        _ => 50.0,
    };
    let circuit_penalty = match circuit {
        Some(SlotCircuitState::HalfOpen) => 30.0,
        Some(SlotCircuitState::Open | SlotCircuitState::Unknown) => 60.0,
        Some(SlotCircuitState::Closed) | None => 0.0,
    };
    base - circuit_penalty
}

fn sort_scored_candidates(items: &mut [ScoredSlotCandidate]) {
    items.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| {
                let a_p95 = a.profile.as_ref().map_or(u64::MAX, |p| p.p95_ms);
                let b_p95 = b.profile.as_ref().map_or(u64::MAX, |p| p.p95_ms);
                a_p95.cmp(&b_p95)
            })
            .then_with(|| a.slot_id.cmp(&b.slot_id))
    });
}

fn collect_slot_candidates(
    status: &AxonEngineStatus,
    normalized_role: &str,
    profiles: &[SlotHealthProfile],
    degraded: &[DegradedSlotEntry],
) -> BTreeMap<String, String> {
    let pool = &status.pool;
    let ready = &pool["readySlots"];
    let mut role_slots: BTreeMap<String, String> = BTreeMap::new();
    let mut opposite_slots: HashSet<String> = HashSet::new();

    let (target_key, opposite_key, target_tier) = if normalized_role == "writer" {
        ("writer", "readonly", "free_writer")
    } else {
        ("readonly", "writer", "free_readonly")
    };

    for entry in ready[target_key].as_array().into_iter().flatten() {
        if let Some(id) = slot_entry_id(entry) {
            role_slots
                .entry(id.to_string())
                .or_insert_with(|| target_tier.to_string());
        }
    }
    for entry in ready[opposite_key].as_array().into_iter().flatten() {
        if let Some(id) = slot_entry_id(entry) {
            opposite_slots.insert(id.to_string());
        }
    }

    if role_slots.is_empty() {
        for acct in pool["cliAccounts"].as_array().into_iter().flatten() {
            let Some(account) = acct["account"].as_str().map(str::trim) else {
                continue;
            };
            if account.is_empty() {
                continue;
            }
            let id = format!("cli:{account}");
            let writer_cap = acct["writerCapable"].as_bool() == Some(true);
            if normalized_role == "writer" {
                if writer_cap {
                    role_slots
                        .entry(id)
                        .or_insert_with(|| "free_writer".to_string());
                } else {
                    opposite_slots.insert(id);
                }
            } else {
                role_slots
                    .entry(id)
                    .or_insert_with(|| "free_readonly".to_string());
            }
        }
        for ranked in pool["onlineRouting"]["ranked"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let Some(id) = swarm_text(ranked, &["slotId", "slot_id", "id"]) else {
                continue;
            };
            let tier = ranked["costTier"]
                .as_str()
                .unwrap_or("free_pool")
                .to_string();
            let writer_cap = ranked["writerCapable"]
                .as_bool()
                .or_else(|| ranked["role"].as_str().map(|r| r == "writer"))
                .unwrap_or(normalized_role != "writer");
            if normalized_role == "writer" && !writer_cap {
                opposite_slots.insert(id.to_string());
            } else {
                role_slots.entry(id.to_string()).or_insert(tier);
            }
        }
    }

    for paid in ready["paid"].as_array().into_iter().flatten() {
        if let Some(id) = slot_entry_id(paid) {
            role_slots
                .entry(id.to_string())
                .or_insert_with(|| "paid".to_string());
        }
    }

    for entry in degraded {
        if !role_slots.contains_key(&entry.slot_id) && !opposite_slots.contains(&entry.slot_id) {
            role_slots.insert(entry.slot_id.clone(), "degraded".to_string());
        }
    }
    for prof in profiles {
        if !role_slots.contains_key(&prof.slot_id) && !opposite_slots.contains(&prof.slot_id) {
            role_slots.insert(prof.slot_id.clone(), target_tier.to_string());
        }
    }

    role_slots
}

/// Evaluates `:4771` slot health telemetry and circuit state to rank healthy slots and build a
/// recommended `exclude_slots` list.
///
/// When every candidate slot is degraded or unhealthy, returns `all_degraded_fallback = true`
/// with non-deadlocking `exclude_slots` (empty) and best-effort `fallback_slots` ordered with
/// `half_open` ahead of `open`.
#[must_use]
pub fn select_healthy_slots(
    status: &AxonEngineStatus,
    role: &str,
    task_profile: Option<&str>,
) -> SlotHealthRoutingDecision {
    let normalized_role = if role.trim().eq_ignore_ascii_case("writer") {
        "writer"
    } else {
        "readonly"
    };
    let normalized_task_profile = task_profile
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let profiles = parse_slot_health_profiles(status);
    let degraded_entries = parse_degraded_slots(status);
    let mut degraded_map: BTreeMap<String, DegradedSlotEntry> = BTreeMap::new();
    for entry in &degraded_entries {
        let should_replace = match degraded_map.get(&entry.slot_id) {
            None => true,
            Some(prev) => {
                // Worst circuit state wins if a slot appears multiple times.
                let rank = |s: SlotCircuitState| match s {
                    SlotCircuitState::Open => 3,
                    SlotCircuitState::Unknown => 2,
                    SlotCircuitState::HalfOpen => 1,
                    SlotCircuitState::Closed => 0,
                };
                rank(entry.state) > rank(prev.state)
            }
        };
        if should_replace {
            degraded_map.insert(entry.slot_id.clone(), entry.clone());
        }
    }

    let candidate_tiers =
        collect_slot_candidates(status, normalized_role, &profiles, &degraded_entries);
    let mut healthy_slots = Vec::new();
    let mut degraded_candidates = Vec::new();
    let mut exclusions = Vec::new();

    for (slot_id, role_tier) in candidate_tiers {
        let profile = match_slot_profile(&slot_id, &profiles, normalized_task_profile.as_deref());
        let deg_entry = degraded_map.get(&slot_id);
        let active_circuit = deg_entry.filter(|e| e.state.is_degraded()).map(|e| e.state);
        let mut exclusion_reasons = Vec::new();

        if let Some(entry) = deg_entry
            && entry.state.is_degraded()
        {
            let detail = entry
                .reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            exclusion_reasons.push(format!("circuit state {:?}{detail}", entry.state));
        }

        if let Some(ref p) = profile
            && p.samples >= MIN_PROFILE_SAMPLES_FOR_EXCLUSION
        {
            if p.success_rate < MIN_HEALTHY_SUCCESS_RATE {
                exclusion_reasons.push(format!(
                    "low successRate {:.1}% across {} samples (min {:.0}%)",
                    p.success_rate * 100.0,
                    p.samples,
                    MIN_HEALTHY_SUCCESS_RATE * 100.0
                ));
            }
            if p.timeout_rate > MAX_HEALTHY_TIMEOUT_RATE {
                exclusion_reasons.push(format!(
                    "high timeoutRate {:.1}% across {} samples (max {:.0}%)",
                    p.timeout_rate * 100.0,
                    p.samples,
                    MAX_HEALTHY_TIMEOUT_RATE * 100.0
                ));
            }
        }

        let score = score_slot_candidate(profile.as_ref(), active_circuit);
        if exclusion_reasons.is_empty() {
            let reason = match &profile {
                Some(p) if p.samples > 0 => format!(
                    "healthy: success={:.1}%, timeout={:.1}%, p95={}ms, samples={}",
                    p.success_rate * 100.0,
                    p.timeout_rate * 100.0,
                    p.p95_ms,
                    p.samples
                ),
                _ => "healthy: cold-start slot (insufficient profile samples)".to_string(),
            };
            healthy_slots.push(ScoredSlotCandidate {
                slot_id,
                role_tier,
                score,
                degraded: false,
                circuit_state: deg_entry.map(|e| e.state),
                profile,
                reason,
            });
        } else {
            let joined = exclusion_reasons.join("; ");
            exclusions.push(ExcludedSlotRecommendation {
                slot_id: slot_id.clone(),
                reason: joined.clone(),
            });
            degraded_candidates.push(ScoredSlotCandidate {
                slot_id,
                role_tier,
                score,
                degraded: true,
                circuit_state: deg_entry.map(|e| e.state),
                profile,
                reason: format!("degraded: {joined}"),
            });
        }
    }

    sort_scored_candidates(&mut healthy_slots);
    sort_scored_candidates(&mut degraded_candidates);
    exclusions.sort_by(|a, b| a.slot_id.cmp(&b.slot_id));

    if healthy_slots.is_empty() {
        let total = degraded_candidates.len();
        let diagnostic = if let Some(best) = degraded_candidates.first() {
            format!(
                "all {total} {normalized_role} slot(s) degraded or unhealthy; non-deadlocking fallback recommends '{}' (score={:.1}, {})",
                best.slot_id, best.score, best.reason
            )
        } else {
            format!(
                "no {normalized_role} slots reported by engine status; routing cannot apply slot exclusions"
            )
        };
        SlotHealthRoutingDecision {
            role: normalized_role.to_string(),
            task_profile: normalized_task_profile,
            healthy_slots: Vec::new(),
            exclude_slots: Vec::new(),
            exclusions,
            all_degraded_fallback: true,
            fallback_slots: degraded_candidates,
            diagnostic,
        }
    } else {
        let exclude_slots: Vec<String> = exclusions.iter().map(|e| e.slot_id.clone()).collect();
        let top = &healthy_slots[0];
        let diagnostic = format!(
            "selected {} healthy {normalized_role} slot(s) (top='{}', score={:.1}), excluding {} unhealthy/degraded slot(s)",
            healthy_slots.len(),
            top.slot_id,
            top.score,
            exclude_slots.len()
        );
        SlotHealthRoutingDecision {
            role: normalized_role.to_string(),
            task_profile: normalized_task_profile,
            healthy_slots,
            exclude_slots,
            exclusions,
            all_degraded_fallback: false,
            fallback_slots: Vec::new(),
            diagnostic,
        }
    }
}

/// Picks a healthy zero-cost local/LAN read-only coprocessor slot for context pre-summarization
/// and search triage.
///
/// Prefers healthy `lan-*` / local read-only slots ordered by lowest `p95_ms`; falls back to the
/// fastest healthy non-paid read-only slot if no LAN/local slot is healthy. Returns `None` when
/// no healthy read-only slot is available.
#[must_use]
pub fn pick_local_coprocessor_slot(status: &AxonEngineStatus) -> Option<LocalCoprocessorSelection> {
    let decision = select_healthy_slots(status, "readonly", None);
    if decision.healthy_slots.is_empty() {
        return None;
    }

    let mut metadata_by_id: HashMap<String, &Value> = HashMap::new();
    for entry in status.pool["readySlots"]["readonly"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(id) = slot_entry_id(entry) {
            metadata_by_id.insert(id.to_string(), entry);
        }
    }

    let eligible: Vec<&ScoredSlotCandidate> = decision
        .healthy_slots
        .iter()
        .filter(|c| c.role_tier != "paid")
        .collect();
    if eligible.is_empty() {
        return None;
    }

    let mut lan_candidates: Vec<&ScoredSlotCandidate> = eligible
        .iter()
        .copied()
        .filter(|c| slot_entry_is_lan_or_local(&c.slot_id, metadata_by_id.get(&c.slot_id).copied()))
        .collect();

    let cmp_latency = |a: &&ScoredSlotCandidate, b: &&ScoredSlotCandidate| {
        let a_p95 = a.profile.as_ref().map_or(u64::MAX, |p| p.p95_ms);
        let b_p95 = b.profile.as_ref().map_or(u64::MAX, |p| p.p95_ms);
        a_p95
            .cmp(&b_p95)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.slot_id.cmp(&b.slot_id))
    };

    if !lan_candidates.is_empty() {
        lan_candidates.sort_by(cmp_latency);
        let picked = lan_candidates[0];
        let p95_ms = picked.profile.as_ref().map(|p| p.p95_ms);
        let success_rate = picked.profile.as_ref().map(|p| p.success_rate);
        return Some(LocalCoprocessorSelection {
            slot_id: picked.slot_id.clone(),
            is_lan_or_local: true,
            p95_ms,
            success_rate,
            reason: format!(
                "selected healthy local/LAN readonly coprocessor '{}' (p95={})",
                picked.slot_id,
                p95_ms.map_or_else(|| "unknown".to_string(), |ms| format!("{ms}ms"))
            ),
        });
    }

    let mut fast_candidates = eligible;
    fast_candidates.sort_by(cmp_latency);
    let picked = fast_candidates[0];
    let p95_ms = picked.profile.as_ref().map(|p| p.p95_ms);
    let success_rate = picked.profile.as_ref().map(|p| p.success_rate);
    Some(LocalCoprocessorSelection {
        slot_id: picked.slot_id.clone(),
        is_lan_or_local: false,
        p95_ms,
        success_rate,
        reason: format!(
            "no healthy local/LAN readonly slot available; selected lowest-p95 healthy readonly slot '{}' (p95={})",
            picked.slot_id,
            p95_ms.map_or_else(|| "unknown".to_string(), |ms| format!("{ms}ms"))
        ),
    })
}
