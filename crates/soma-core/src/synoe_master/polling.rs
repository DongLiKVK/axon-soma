//! Catch-up inbox polling (`inbox_since` limit 1..=50) and run event polling (`synoe_watch`
//! plus `axon_job_status`). Enforces notification-before-cursor durability and binding guards.

use axon_protocol::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::synoe_master::clients::{AxonPhaseClient, GovernanceMcpClient};
use crate::synoe_master::dispatch::record_terminal_usage;
use crate::synoe_master::event_log::EventIngestOutcome;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    ControlState, ExecutionState, GovernanceInboxItem, MasterError, MasterRunRecord,
    NotificationRecord, RunBinding,
};
use crate::synoe_master::validation::validate_binding_match;

/// Summary of an `inbox_since` catch-up poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPollResult {
    pub items_received: usize,
    pub new_notifications: usize,
    pub next_cursor: u64,
    pub has_more: bool,
    pub delivery_mode: String,
}

/// Bounded `inbox_since` poll. Persists notifications + dedup keys BEFORE advancing cursor.
pub fn run_poll_inbox<G>(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    limit: u64,
    now_sec: u64,
    with_gov: G,
) -> Result<InboxPollResult, MasterError>
where
    G: FnOnce(
        &dyn Fn(&GovernanceMcpClient) -> Result<Value, MasterError>,
    ) -> Result<Value, MasterError>,
{
    let bounded = limit.clamp(1, 50);
    let after_cursor = store.snapshot().inbox_cursor;
    let out = with_gov(&|g| g.inbox_since(after_cursor, bounded))?;
    let payload = out.get("output").unwrap_or(&out);
    let items_val = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let next_cursor = payload
        .get("next_cursor")
        .and_then(Value::as_u64)
        .unwrap_or(after_cursor);
    let has_more = payload
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut new_notifications = 0usize;
    for raw in &items_val {
        let item: GovernanceInboxItem = serde_json::from_value(raw.clone())
            .map_err(|e| MasterError::InvalidInput(format!("invalid inbox item: {e}")))?;
        if !registry
            .authorized_projects
            .contains_key(&item.binding.project)
        {
            return Err(MasterError::Conflict(format!(
                "inbox item for unauthorized project '{}'",
                item.binding.project
            )));
        }
        let digest = item
            .manifest_sha256
            .clone()
            .unwrap_or_else(|| sha256_hex(item.event_id.as_bytes()));
        let notif = NotificationRecord {
            notification_id: format!("ntf_{}", &Uuid::new_v4().simple().to_string()[..12]),
            dedup_key: String::new(),
            binding: item.binding.clone(),
            event_id: item.event_id.clone(),
            digest,
            kind: item.kind.clone(),
            candidate_sha256: item.binding.candidate_sha256.clone(),
            diff_summary: None,
            missing_evidence: vec!["preaccept".into(), "independent_verdict".into()],
            next_step: "inspect_external_package".into(),
            delivery_mode: "catch_up_on_open".into(),
            created_at_sec: now_sec,
        };
        if store.persist_notification_before_cursor(notif, None)? {
            new_notifications += 1;
        }
    }
    if next_cursor > after_cursor {
        store.advance_inbox_cursor(next_cursor)?;
    }
    Ok(InboxPollResult {
        items_received: items_val.len(),
        new_notifications,
        next_cursor,
        has_more,
        delivery_mode: "catch_up_on_open".into(),
    })
}

/// Polls `synoe_watch` and (if accepted) `axon_job_status`. Rejects wrong binding BEFORE
/// writing cache or cursor. Poll failures after acceptance only increment `observation_gaps`.
pub fn run_poll_run<G, A>(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    run_id: &str,
    now_sec: u64,
    with_gov: G,
    with_axon: A,
) -> Result<MasterRunRecord, MasterError>
where
    G: FnOnce(
        &dyn Fn(&GovernanceMcpClient) -> Result<Value, MasterError>,
    ) -> Result<Value, MasterError>,
    A: FnOnce(
        &dyn Fn(&AxonPhaseClient) -> Result<Value, MasterError>,
    ) -> Result<Value, MasterError>,
{
    let run = store.get_run(run_id)?;
    let after_seq = store
        .snapshot()
        .watch_cursors
        .get(run_id)
        .copied()
        .unwrap_or(0);
    if registry.governance_mcp.is_some() {
        let proj = run.binding.project.clone();
        match with_gov(&|g| g.watch(&proj, run_id, after_seq, 50)) {
            Ok(watch_val) => {
                let events = watch_val
                    .get("events")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut highest_seq = after_seq;
                for ev in &events {
                    let binding_val = ev.get("binding").cloned().ok_or_else(|| {
                        MasterError::InvalidInput("watch event missing binding".into())
                    })?;
                    let incoming: RunBinding = serde_json::from_value(binding_val)
                        .map_err(|e| MasterError::InvalidInput(e.to_string()))?;
                    validate_binding_match(&run.binding, &incoming, true)?;
                    let src_seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0);
                    let event_id = ev
                        .get("event_id")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let ev_type = ev
                        .get("event_type")
                        .and_then(Value::as_str)
                        .unwrap_or("watch.event");
                    if let EventIngestOutcome::Appended { .. } = store.record_event(
                        run_id,
                        event_id,
                        src_seq,
                        incoming,
                        ev_type,
                        ev.clone(),
                        now_sec,
                    )? {
                        highest_seq = highest_seq.max(src_seq);
                    }
                }
                if highest_seq > after_seq {
                    store.set_watch_cursor(run_id, highest_seq)?;
                }
            }
            Err(_) => return bump_observation_gap(store, run_id, now_sec),
        }
    }
    if let Some(job_id) = &run.external_job_id
        && registry.axon_mcp.is_some()
    {
        let jid = job_id.clone();
        match with_axon(&|a| a.poll_job_status(&jid)) {
            Ok(status_val) => {
                if status_val.get("terminal").and_then(Value::as_bool) == Some(true) {
                    return store.update_run(run_id, |r| {
                        r.control_state = ControlState::CompletedUnverified;
                        r.execution_state = ExecutionState::ExecutionTerminal;
                        r.budget.reserved_tokens = 0;
                        record_terminal_usage(r, &status_val, "axon_async_terminal");
                        r.updated_at_sec = now_sec;
                        Ok(())
                    });
                }
            }
            Err(_) => return bump_observation_gap(store, run_id, now_sec),
        }
    }
    store.get_run(run_id)
}

fn bump_observation_gap(
    store: &MasterStore,
    run_id: &str,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    store.update_run(run_id, |r| {
        r.observation_gaps = r.observation_gaps.saturating_add(1);
        r.updated_at_sec = now_sec;
        Ok(())
    })
}
