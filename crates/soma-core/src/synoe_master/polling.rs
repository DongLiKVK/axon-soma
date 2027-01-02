//! Catch-up inbox polling (`synoe.inbox-since/2`), safe single catch-up & quarantine
//! reinspection, plus `synoe_watch` (using `submit_run_id`) and `axon_job_status` (`axon.handoff/1`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::synoe_master::axon_client::AxonPhaseClient;
use crate::synoe_master::axon_receipt::{AxonHandoffOutcome, parse_axon_handoff_receipt};
use crate::synoe_master::clients::GovernanceMcpClient;
use crate::synoe_master::dispatch::apply_receipt_meta;
use crate::synoe_master::event_log::EventIngestOutcome;
use crate::synoe_master::handoff_client::GovernanceHandoffClient;
use crate::synoe_master::inbox_parse::{
    parse_inbox_page, parse_single_inbox_item, parse_watch_event,
};
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    AdapterStatus, ControlState, DecisionState, ExecutionState, MasterError, MasterRunRecord,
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
    let cur = if let Some(proj) = project {
        store
            .snapshot()
            .inbox_cursors
            .get(proj)
            .copied()
            .unwrap_or(0)
    } else {
        store.snapshot().inbox_cursor
    };
    poll_inbox_from_cursor(
        store,
        registry,
        handoff_client,
        project,
        cur,
        limit,
        true,
        now_sec,
    )
}

/// Safe single catch-up read starting at `from_cursor` without moving cursor backward.
pub fn run_catch_up_inbox_once(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    handoff_client: &GovernanceHandoffClient,
    project: Option<&str>,
    from_cursor: u64,
    limit: u64,
    now_sec: u64,
) -> Result<InboxPollResult, MasterError> {
    poll_inbox_from_cursor(
        store,
        registry,
        handoff_client,
        project,
        from_cursor,
        limit,
        false,
        now_sec,
    )
}

#[allow(clippy::too_many_arguments)]
fn poll_inbox_from_cursor(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    handoff_client: &GovernanceHandoffClient,
    project: Option<&str>,
    after_cursor: u64,
    limit: u64,
    advance_cursor: bool,
    now_sec: u64,
) -> Result<InboxPollResult, MasterError> {
    let bounded = limit.clamp(1, 50);
    let handoff_cfg = if let Some(proj) = project {
        registry.handoff_for_project(proj).ok_or_else(|| {
            MasterError::Blocked(format!("missing integration: governance_handoff ({proj})"))
        })?
    } else {
        registry
            .governance_handoff
            .as_ref()
            .ok_or_else(|| MasterError::Blocked("missing integration: governance_handoff".into()))?
    };

    let caps = handoff_client.capabilities(handoff_cfg).unwrap_or_default();
    let resp = handoff_client.inbox_since(handoff_cfg, after_cursor, bounded)?;
    if resp.status != AdapterStatus::Ok {
        return Err(MasterError::Blocked(format!(
            "governance_handoff inbox_since blocked: {:?}",
            resp.errors
        )));
    }
    let payload = resp.output.unwrap_or(Value::Null);
    let page = parse_inbox_page(
        &payload,
        after_cursor,
        registry,
        project,
        caps.inbox_since_schema.as_deref(),
        caps.legacy_inbox_compat,
        now_sec,
    );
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
    if advance_cursor && page.next_cursor > after_cursor {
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

/// Safely reinspects quarantined inbox items, retaining audit records and promoting valid entries.
pub fn run_reinspect_quarantined_inbox(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    project: Option<&str>,
    now_sec: u64,
) -> Result<usize, MasterError> {
    let items = store.snapshot().quarantined_inbox_items;
    let mut promoted_count = 0usize;
    for (idx, q) in items.iter().enumerate() {
        if q.source == "upstream_isolated" || q.promoted_notification_id.is_some() {
            continue;
        }
        if let Some(proj) = project
            && q.project.as_deref() != Some(proj)
        {
            continue;
        }
        let parsed = parse_single_inbox_item(
            &q.raw_item,
            registry,
            project,
            Some("synoe.inbox-since/2"),
            false,
            now_sec,
        );
        if let Ok(notif) = parsed {
            if store.mark_quarantined_reinspected(idx, now_sec, Some(notif))? {
                promoted_count += 1;
            }
        } else {
            let _ = store.mark_quarantined_reinspected(idx, now_sec, None)?;
        }
    }
    Ok(promoted_count)
}

/// Polls `synoe_watch` (using `submit_run_id` when mapped) and `axon_job_status` (`jobId`).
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
    let watch_run_id = run.submit_run_id.as_deref().unwrap_or(run_id).to_string();
    if registry.governance_mcp.is_some() {
        let proj = run.binding.project.clone();
        match with_gov(&|g| g.watch(&proj, &watch_run_id, after_seq, 50)) {
            Ok(watch_val) => {
                let events = watch_val
                    .get("events")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut highest_seq = after_seq;
                for ev in &events {
                    let (mut incoming, event_id, src_seq, ev_type) =
                        parse_watch_event(ev, &run.binding)?;
                    // Map submit_run_id events back to logical run_id before binding check.
                    if let Some(logical) = store.lookup_logical_run_id(&incoming.run_id)
                        && logical == run.binding.run_id
                    {
                        incoming.run_id = logical;
                    }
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
                if status_val.get("synoeProjection").is_some() {
                    let outcome = parse_axon_handoff_receipt(&status_val, &run.binding, None)?;
                    return apply_poll_handoff(store, run_id, outcome, now_sec);
                }
                if let Some(job) = status_val.get("job").and_then(Value::as_object) {
                    let st = job.get("status").and_then(Value::as_str).unwrap_or("");
                    if matches!(st, "completed" | "failed" | "cancelled") {
                        let usage = job.get("usage").and_then(Value::as_object);
                        let known = usage
                            .and_then(|u| u.get("usageKnown"))
                            .and_then(Value::as_bool);
                        let tok = usage
                            .and_then(|u| u.get("totalTokens"))
                            .and_then(Value::as_u64);
                        return store.update_run(run_id, |r| {
                            r.control_state = if st == "failed" {
                                ControlState::Blocked
                            } else if st == "cancelled" {
                                ControlState::Stopped
                            } else {
                                ControlState::CompletedUnverified
                            };
                            r.execution_state = if st == "failed" {
                                ExecutionState::Failed
                            } else if st == "cancelled" {
                                ExecutionState::Stopped
                            } else {
                                ExecutionState::ExecutionTerminal
                            };
                            r.budget.reserved_tokens = 0;
                            if known == Some(false) || tok.is_none() {
                                r.budget.unknown_cost_present = true;
                                let item = format!(
                                    "axon_async_tokens_unknown:{}:{}",
                                    r.binding.run_id, r.binding.attempt_id
                                );
                                if !r.budget.unknown_items.contains(&item) {
                                    r.budget.unknown_items.push(item);
                                }
                            } else if let Some(t) = tok {
                                r.budget.spent_tokens = r.budget.spent_tokens.saturating_add(t);
                            }
                            r.updated_at_sec = now_sec;
                            Ok(())
                        });
                    }
                }
            }
            Err(_) => return bump_observation_gap(store, run_id, now_sec),
        }
    }
    store.get_run(run_id)
}

fn apply_poll_handoff(
    store: &MasterStore,
    run_id: &str,
    outcome: AxonHandoffOutcome,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    store.update_run(run_id, |r| {
        if r.execution_state == ExecutionState::ExecutionTerminal {
            return Ok(());
        }
        match outcome {
            AxonHandoffOutcome::CompletedUnverified { meta, .. } => {
                r.control_state = ControlState::CompletedUnverified;
                r.execution_state = ExecutionState::ExecutionTerminal;
                r.budget.reserved_tokens = 0;
                apply_receipt_meta(r, &meta, true);
            }
            AxonHandoffOutcome::TerminalFailed { meta, .. } => {
                r.control_state = ControlState::Blocked;
                r.execution_state = ExecutionState::Failed;
                r.decision_state = DecisionState::Blocked;
                r.budget.reserved_tokens = 0;
                apply_receipt_meta(r, &meta, true);
            }
            AxonHandoffOutcome::TerminalStopped { meta, .. } => {
                r.control_state = ControlState::Stopped;
                r.execution_state = ExecutionState::Stopped;
                r.decision_state = DecisionState::UserStopped;
                r.budget.reserved_tokens = 0;
                apply_receipt_meta(r, &meta, true);
            }
            AxonHandoffOutcome::DispatchUnknown {
                diagnostic, meta, ..
            } => {
                r.control_state = ControlState::PausedReconciliation;
                r.execution_state = ExecutionState::DispatchUnknown;
                r.blocked_reason = Some(diagnostic);
                apply_receipt_meta(r, &meta, false);
            }
            AxonHandoffOutcome::Accepted { meta, .. }
            | AxonHandoffOutcome::Running { meta, .. } => {
                apply_receipt_meta(r, &meta, false);
            }
        }
        r.updated_at_sec = now_sec;
        Ok(())
    })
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
