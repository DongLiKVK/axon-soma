//! Controlled single-path `governance_handoff` commit, claim (with binding), lossless
//! `axon_phase` schema mapping, empty-arg `axon_status` verification, dispatch, and
//! monotonic `source_seq >= 1` `observe` reporting.

use serde_json::{Value, json};

use crate::synoe_master::axon_client::{AxonDispatchResult, AxonPhaseClient};
use crate::synoe_master::axon_schema::{map_phase_intent_to_schema, parse_axon_job_terminal};
use crate::synoe_master::handoff_client::GovernanceHandoffClient;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    AdapterStatus, ControlState, DecisionState, ExecutionState, MasterError, MasterRunRecord,
};
use crate::synoe_master::validation::{
    validate_axon_phase_intent, validate_ref_id, validate_synoe_submit_whitelist,
};

/// Commits via `governance_handoff` using approved `request_sha256`, claims with `binding`,
/// verifies empty-arg `axon_status`, maps `axon_phase` losslessly, dispatches, and observes.
#[allow(clippy::too_many_arguments)]
pub fn run_commit_and_dispatch<A>(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    handoff_client: &GovernanceHandoffClient,
    run_id: &str,
    submit_commit: &Value,
    policy_ref: &str,
    axon_phase_intent: &Value,
    estimated_tokens: u64,
    now_sec: u64,
    mut with_axon: A,
) -> Result<MasterRunRecord, MasterError>
where
    A: FnMut(
        &dyn Fn(&AxonPhaseClient) -> Result<AxonDispatchResult, MasterError>,
    ) -> Result<AxonDispatchResult, MasterError>,
{
    store.ensure_writable()?;
    store.ensure_lease_owner(run_id, &registry.owner_id)?;
    validate_ref_id(policy_ref)?;
    let run = store.get_run(run_id)?;
    ensure_active_auth(&run, now_sec)?;
    if matches!(
        run.control_state,
        ControlState::DispatchUnknown | ControlState::PausedReconciliation
    ) || run.execution_state == ExecutionState::DispatchUnknown
    {
        return Err(MasterError::Blocked(
            "dispatch_unknown requires reconciliation before any new submit/dispatch".into(),
        ));
    }
    if submit_commit.get("mode").and_then(Value::as_str) != Some("commit") {
        return Err(MasterError::InvalidInput(
            "commit_and_dispatch requires mode == 'commit'".into(),
        ));
    }
    let _ = validate_synoe_submit_whitelist(submit_commit)?;
    validate_submit_matches_auth(&run, registry, submit_commit)?;
    let approved_sha = run.request_sha256.clone().ok_or_else(|| {
        MasterError::Blocked("commit requires authoritative request_sha256 from preview".into())
    })?;
    let idem_key = submit_commit["idempotency_key"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let in_flight = matches!(
        run.control_state,
        ControlState::QueuedLocal | ControlState::Claimed | ControlState::Running
    );
    if let Some(existing_run) =
        store.check_or_record_submit_idempotency(&idem_key, &approved_sha, run_id)?
    {
        if existing_run == run_id && in_flight {
            return Ok(run);
        }
        return Err(MasterError::Conflict(
            "idempotency_key already bound to a different dispatch".into(),
        ));
    }
    if in_flight {
        return Err(MasterError::Conflict(
            "run already has an in-flight dispatch; refusing duplicate submit".into(),
        ));
    }
    run.budget
        .check_continuable(now_sec, estimated_tokens)
        .map_err(MasterError::Budget)?;

    let validated_phase = validate_axon_phase_intent(axon_phase_intent)?;
    if let Some(summary) = &run.approved_plan_summary
        && let Some(approved_goal) = summary.get("goal").and_then(Value::as_str)
        && validated_phase.get("goal").and_then(Value::as_str) != Some(approved_goal)
    {
        return Err(MasterError::Conflict(
            "axon_phase goal does not match approved preview intent".into(),
        ));
    }

    let handoff_cfg = registry
        .handoff_for_project(&run.binding.project)
        .ok_or_else(|| MasterError::Blocked("missing integration: governance_handoff".into()))?;
    let mut commit_input = submit_commit.clone();
    if let Some(obj) = commit_input.as_object_mut() {
        obj.insert("request_sha256".into(), Value::String(approved_sha.clone()));
    }
    let commit_resp = handoff_client.commit(handoff_cfg, &run.binding, commit_input)?;
    if commit_resp.status != AdapterStatus::Ok {
        return Err(MasterError::Blocked(format!(
            "governance_handoff commit blocked: {:?}",
            commit_resp.errors
        )));
    }
    let commit_out = commit_resp.output.unwrap_or(Value::Null);
    if let Some(returned_sha) = commit_out.get("request_sha256").and_then(Value::as_str)
        && returned_sha != approved_sha
    {
        return Err(MasterError::Conflict(
            "commit request_sha256 differs from approved preview digest".into(),
        ));
    }
    let gov_run_id = commit_out
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or(run_id);
    if gov_run_id != run_id {
        store.map_external_run_id(gov_run_id, run_id)?;
    }

    store.update_run(run_id, |r| {
        r.idempotency_key = Some(idem_key.clone());
        r.budget.reserved_tokens = r.budget.reserved_tokens.saturating_add(estimated_tokens);
        r.control_state = ControlState::QueuedLocal;
        r.execution_state = ExecutionState::QueuedLocal;
        r.updated_at_sec = now_sec;
        Ok(())
    })?;

    let claim_resp = handoff_client.claim(
        handoff_cfg,
        &run.binding,
        json!({
            "request_sha256": approved_sha,
            "owner_id": registry.owner_id,
            "policy_ref": policy_ref,
        }),
    )?;
    if claim_resp.status != AdapterStatus::Ok {
        return Err(MasterError::Blocked(format!(
            "governance_handoff claim blocked: {:?}",
            claim_resp.errors
        )));
    }
    let claim_out = claim_resp.output.unwrap_or(Value::Null);
    let claim_ref = claim_out
        .get("claim_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| MasterError::Blocked("claim response missing claim_ref".into()))?
        .to_string();
    let phase_ref = claim_out
        .get("phase_ref")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| run.phase_ref.clone())
        .ok_or_else(|| MasterError::Blocked("claim response missing phase_ref".into()))?;
    if let Some(prev_phase) = &run.phase_ref
        && prev_phase != &phase_ref
    {
        return Err(MasterError::Conflict(
            "claim phase_ref does not match approved preview phase_ref".into(),
        ));
    }
    store.update_run(run_id, |r| {
        r.claim_ref = Some(claim_ref.clone());
        r.phase_ref = Some(phase_ref);
        r.control_state = ControlState::Claimed;
        r.updated_at_sec = now_sec;
        Ok(())
    })?;

    let expected_root = registry
        .authorized_projects
        .get(&run.binding.project)
        .map(|p| p.repo_root.clone())
        .ok_or_else(|| MasterError::Unauthorized("missing project auth binding".into()))?;
    let proj = run.binding.project.clone();
    let baseline = run.binding.baseline_commit.clone();

    let dispatch_res = with_axon(&|a| {
        let sb = a.verify_session_binding(&proj, &expected_root, &baseline)?;
        let mapped =
            map_phase_intent_to_schema(&validated_phase, a.tool_schema("axon_phase"), &sb)?;
        a.submit_phase(&mapped)
    })?;

    let (mut updated, obs_ref) = match dispatch_res {
        AxonDispatchResult::SyncTerminal { output } => {
            let u = store.update_run(run_id, |r| {
                r.control_state = ControlState::CompletedUnverified;
                r.execution_state = ExecutionState::ExecutionTerminal;
                r.budget.reserved_tokens = 0;
                r.executor_id = output
                    .get("executor_id")
                    .or_else(|| output.get("executorId"))
                    .and_then(Value::as_str)
                    .map(String::from);
                let (_term, tok_opt, unknown) = parse_axon_job_terminal(&output);
                record_terminal_usage_opt(r, tok_opt, unknown, "axon_sync_terminal");
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            (u, "obs_sync_terminal")
        }
        AxonDispatchResult::AsyncAccepted { job_id, receipt } => {
            let u = store.update_run(run_id, |r| {
                r.external_job_id = Some(job_id);
                r.executor_id = receipt
                    .get("executor_id")
                    .or_else(|| receipt.get("executorId"))
                    .and_then(Value::as_str)
                    .map(String::from);
                r.control_state = ControlState::Running;
                r.execution_state = ExecutionState::Running;
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            (u, "obs_async_accepted")
        }
        AxonDispatchResult::DispatchUnknown { diagnostic } => {
            let u = store.update_run(run_id, |r| {
                r.control_state = ControlState::PausedReconciliation;
                r.execution_state = ExecutionState::DispatchUnknown;
                r.decision_state = DecisionState::Blocked;
                r.blocked_reason = Some(format!(
                    "dispatch_unknown (reservation preserved, no auto-redispatch): {diagnostic}"
                ));
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            (u, "obs_dispatch_unknown")
        }
    };

    let obs_seq = updated.next_observe_seq.max(1);
    let ev_id = format!("ev_obs_{run_id}_{obs_seq}");
    let obs_res = handoff_client.observe(
        handoff_cfg,
        &updated.binding,
        &claim_ref,
        &ev_id,
        obs_seq,
        obs_ref,
    );
    match obs_res {
        Ok(r) if r.status == AdapterStatus::Ok => {
            updated = store.update_run(run_id, |rec| {
                rec.next_observe_seq = obs_seq.saturating_add(1);
                Ok(())
            })?;
        }
        Ok(r) => {
            let msg = format!("observe rejected: {:?}", r.errors);
            let _ = store.update_run(run_id, |rec| {
                rec.observation_gaps = rec.observation_gaps.saturating_add(1);
                rec.blocked_reason = Some(msg.clone());
                Ok(())
            });
            return Err(MasterError::Blocked(msg));
        }
        Err(err) => {
            let _ = store.update_run(run_id, |rec| {
                rec.observation_gaps = rec.observation_gaps.saturating_add(1);
                rec.blocked_reason = Some(format!("observe transport error: {err}"));
                Ok(())
            });
            return Err(err);
        }
    }
    Ok(updated)
}

/// Checks that a run is not revoked, terminal, or expired.
pub fn ensure_active_auth(run: &MasterRunRecord, now_sec: u64) -> Result<(), MasterError> {
    if run.revoked {
        return Err(MasterError::Unauthorized(
            "run authorization has been revoked".into(),
        ));
    }
    if run.control_state.is_terminal() {
        return Err(MasterError::Conflict("run is already terminal".into()));
    }
    if run.budget.is_expired(now_sec) {
        return Err(MasterError::Expired(format!(
            "authorization expired at {}",
            run.budget.expires_at_sec
        )));
    }
    Ok(())
}

/// Validates a `synoe_submit` payload matches the run binding and project ref allowlists.
pub fn validate_submit_matches_auth(
    run: &MasterRunRecord,
    registry: &TrustedServiceRegistry,
    submit: &Value,
) -> Result<(), MasterError> {
    if submit.get("project").and_then(Value::as_str) != Some(run.binding.project.as_str()) {
        return Err(MasterError::Conflict(
            "submit project mismatch with run binding".into(),
        ));
    }
    if submit.get("goal_id").and_then(Value::as_str) != Some(run.binding.goal_id.as_str()) {
        return Err(MasterError::Conflict(
            "submit goal_id mismatch with run binding".into(),
        ));
    }
    if submit.get("expected_head").and_then(Value::as_str)
        != Some(run.binding.baseline_commit.as_str())
    {
        return Err(MasterError::Conflict(
            "submit expected_head mismatch with baseline".into(),
        ));
    }
    let auth = registry
        .authorized_projects
        .get(&run.binding.project)
        .ok_or_else(|| MasterError::Unauthorized("project not authorized".into()))?;
    for (field, allowed) in [
        ("context_ids", &auth.allowed_context_ids),
        ("write_ids", &auth.allowed_write_ids),
    ] {
        if let Some(arr) = submit.get(field).and_then(Value::as_array) {
            for item in arr.iter().filter_map(Value::as_str) {
                if !allowed.contains(item) {
                    return Err(MasterError::Unauthorized(format!(
                        "unauthorized {field} entry '{item}'"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Records terminal token usage or explicitly marks cost unknown if absent/unmeasured.
pub fn record_terminal_usage_opt(
    run: &mut MasterRunRecord,
    tokens: Option<u64>,
    explicitly_unknown: bool,
    source_tag: &str,
) {
    if let Some(tok) = tokens
        && !explicitly_unknown
    {
        run.budget.spent_tokens = run.budget.spent_tokens.saturating_add(tok);
    } else {
        run.budget.unknown_cost_present = true;
        let item = format!(
            "{source_tag}_tokens_unknown:{}:{}",
            run.binding.run_id, run.binding.attempt_id
        );
        if !run.budget.unknown_items.contains(&item) {
            run.budget.unknown_items.push(item);
        }
    }
}
