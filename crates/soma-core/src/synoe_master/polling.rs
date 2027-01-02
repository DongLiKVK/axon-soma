//! Catch-up inbox polling (`governance_handoff.inbox_since` limit 1..=50) with per-project
//! cursors & quarantine isolation, plus `synoe_watch` (flat or nested) and `axon_job_status`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::synoe_master::axon_client::AxonPhaseClient;
use crate::synoe_master::axon_schema::parse_axon_job_terminal;
use crate::synoe_master::clients::GovernanceMcpClient;
use crate::synoe_master::dispatch::record_terminal_usage_opt;
use crate::synoe_master::event_log::EventIngestOutcome;
use crate::synoe_master::handoff_client::GovernanceHandoffClient;
use crate::synoe_master::inbox_parse::{parse_inbox_page, parse_watch_event};
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    AdapterStatus, ControlState, ExecutionState, MasterError, MasterRunRecord,
};
use crate::synoe_master::validation::validate_binding_match;

/// Summary of an `inbox_since` catch-up poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPollResult {
    pub items_received: usize,
    pub new_notifications: usize,
    #[serde(default)]
    pub quarantined_items: usize,
    pub next_cursor: u64,
    pub has_more: bool,
    pub delivery_mode: String,
    #[serde(default)]
    pub project: Option<String>,
}

/// Polls a specific project's independent `governance_handoff` inbox (or global fallback).
pub fn run_poll_inbox_for_project(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    handoff_client: &GovernanceHandoffClient,
    project: Option<&str>,
    limit: u64,
    now_sec: u64,
) -> Result<InboxPollResult, MasterError> {
    let bounded = limit.clamp(1, 50);
    let (handoff_cfg, after_cursor) = if let Some(proj) = project {
        let cfg = registry.handoff_for_project(proj).ok_or_else(|| {
            MasterError::Blocked(format!("missing integration: governance_handoff ({proj})"))
        })?;
        let cur = store
            .snapshot()
            .inbox_cursors
            .get(proj)
            .copied()
            .unwrap_or(0);
        (cfg, cur)
    } else {
        let cfg = registry.governance_handoff.as_ref().ok_or_else(|| {
            MasterError::Blocked("missing integration: governance_handoff".into())
        })?;
        (cfg, store.snapshot().inbox_cursor)
    };

    let resp = handoff_client.inbox_since(handoff_cfg, after_cursor, bounded)?;
    if resp.status != AdapterStatus::Ok {
        return Err(MasterError::Blocked(format!(
            "governance_handoff inbox_since blocked: {:?}",
            resp.errors
        )));
    }
    let payload = resp.output.unwrap_or(Value::Null);
    let page = parse_inbox_page(&payload, after_cursor, registry, project, now_sec);
    let items_received = page.notifications.len() + page.quarantined.len();
    let quarantined_items = page.quarantined.len();

    let mut new_notifications = 0usize;
    for notif in page.notifications {
        if store.persist_notification_before_cursor(notif, None)? {
            new_notifications += 1;
        }
    }
    if !page.quarantined.is_empty() {
        store.append_quarantined_inbox_items(page.quarantined)?;
    }
    if page.next_cursor > after_cursor {
        if let Some(proj) = project {
            store.advance_project_inbox_cursor(proj, page.next_cursor)?;
        } else {
            store.advance_inbox_cursor(page.next_cursor)?;
        }
    }
    Ok(InboxPollResult {
        items_received,
        new_notifications,
        quarantined_items,
        next_cursor: page.next_cursor,
        has_more: page.has_more,
        delivery_mode: "catch_up_on_open".into(),
        project: project.map(String::from),
    })
}

/// Polls `synoe_watch` (flat or nested events) and `axon_job_status` (camelCase `jobId`).
/// Terminal usage is recorded at most once when transitioning out of non-terminal execution.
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
                    let (incoming, event_id, src_seq, ev_type) =
                        parse_watch_event(ev, &run.binding)?;
                    validate_binding_match(&run.binding, &incoming, true)?;
                    if let EventIngestOutcome::Appended { .. } = store.record_event(
                        run_id,
                        &event_id,
                        src_seq,
                        incoming,
                        &ev_type,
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
    if run.execution_state != ExecutionState::ExecutionTerminal
        && let Some(job_id) = &run.external_job_id
        && registry.axon_mcp.is_some()
    {
        let jid = job_id.clone();
        match with_axon(&|a| a.poll_job_status(&jid)) {
            Ok(status_val) => {
                let (is_terminal, tok_opt, unknown) = parse_axon_job_terminal(&status_val);
                if is_terminal {
                    return store.update_run(run_id, |r| {
                        if r.execution_state == ExecutionState::ExecutionTerminal {
                            return Ok(());
                        }
                        r.control_state = ControlState::CompletedUnverified;
                        r.execution_state = ExecutionState::ExecutionTerminal;
                        r.budget.reserved_tokens = 0;
                        record_terminal_usage_opt(r, tok_opt, unknown, "axon_async_terminal");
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
