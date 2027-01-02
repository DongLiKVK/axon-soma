//! Plan preview (`S2`), controlled submit (`local_queue`), claim, `axon_phase` validation,
//! single-repo root check, dispatch (sync terminal / async accepted / unknown), and redacted observe.

use serde_json::{Value, json};

use crate::synoe_master::clients::{AxonDispatchResult, AxonPhaseClient, GovernanceMcpClient};
use crate::synoe_master::line_client::LocalLineJsonClient;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    AdapterStatus, ControlState, DecisionState, ExecutionState, MasterError, MasterRunRecord,
};
use crate::synoe_master::validation::{
    validate_axon_phase_intent, validate_ref_id, validate_synoe_submit_whitelist,
};

/// Executes S2 plan preview without queuing any execution.
#[allow(clippy::too_many_arguments)]
pub fn run_preview_plan<G>(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    line_client: &LocalLineJsonClient,
    run_id: &str,
    source_ref: &str,
    scope_ref: &str,
    budget_ref: &str,
    pool_ref: &str,
    cohort_ref: &str,
    model_lock: Option<&str>,
    query: &str,
    submit_preview: &Value,
    now_sec: u64,
    with_gov: G,
) -> Result<MasterRunRecord, MasterError>
where
    G: FnOnce(
        &dyn Fn(&GovernanceMcpClient) -> Result<Value, MasterError>,
    ) -> Result<Value, MasterError>,
{
    store.ensure_writable()?;
    store.ensure_lease_owner(run_id, &registry.owner_id)?;
    let run = store.get_run(run_id)?;
    ensure_active_auth(&run, now_sec)?;
    for r in [source_ref, scope_ref, budget_ref, pool_ref, cohort_ref] {
        validate_ref_id(r)?;
    }
    if let Some(mode) = submit_preview.get("mode").and_then(Value::as_str)
        && mode != "preview"
    {
        return Err(MasterError::InvalidInput(
            "preview_plan requires submit_preview.mode == 'preview'".into(),
        ));
    }
    let preview_sha = validate_synoe_submit_whitelist(submit_preview)?;
    validate_submit_matches_auth(&run, registry, submit_preview)?;

    let mut enra_advisory = None;
    if let Some(enra_cfg) = &registry.enra {
        let resp = line_client.call(
            enra_cfg,
            "recall",
            &run.binding,
            json!({
                "query_scope": { "project": run.binding.project, "baseline_commit": run.binding.baseline_commit },
                "query": query,
                "as_of_sec": now_sec,
            }),
        )?;
        let out = resp.output.unwrap_or(Value::Null);
        if out
            .get("grants_execution_authority")
            .and_then(Value::as_bool)
            != Some(false)
        {
            return Err(MasterError::Unauthorized(
                "enra recall MUST return grants_execution_authority=false".into(),
            ));
        }
        enra_advisory = Some(out);
    }

    let mut cote_advisory = None;
    if let Some(cote_cfg) = &registry.cote {
        let resp = line_client.call(
            cote_cfg,
            "select",
            &run.binding,
            json!({ "pool_ref": pool_ref, "cohort_ref": cohort_ref, "model_lock": model_lock }),
        )?;
        cote_advisory = resp.output;
    }

    let ortu_cfg = registry
        .ortu
        .as_ref()
        .ok_or_else(|| MasterError::Blocked("missing integration: ortu".into()))?;
    let ortu_resp = line_client.call(
        ortu_cfg,
        "plan",
        &run.binding,
        json!({
            "goal_summary": run.goal_summary,
            "source_ref": source_ref,
            "scope_ref": scope_ref,
            "criteria": run.acceptance_criteria,
            "budget_ref": budget_ref,
        }),
    )?;
    if ortu_resp.status != AdapterStatus::Ok {
        return Err(MasterError::Blocked(format!(
            "ortu plan blocked: {:?}",
            ortu_resp.errors
        )));
    }
    let plan_out = ortu_resp.output.unwrap_or(Value::Null);
    let open_questions = plan_out
        .get("open_questions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    if registry.governance_mcp.is_some() {
        let preview_clone = submit_preview.clone();
        let gov_preview = with_gov(&|g| g.synoe_submit(preview_clone.clone()))?;
        if gov_preview.get("queued").and_then(Value::as_bool) == Some(true) {
            return Err(MasterError::Conflict(
                "governance synoe_submit preview must never queue work".into(),
            ));
        }
    }

    store.update_run(run_id, |r| {
        r.enra_advisory = enra_advisory;
        r.cote_advisory = cote_advisory;
        r.latest_plan = Some(plan_out);
        r.open_questions = open_questions;
        r.request_sha256 = Some(preview_sha);
        r.control_state = ControlState::PlanPreviewed;
        r.missing_integrations = registry.missing_integrations();
        r.updated_at_sec = now_sec;
        Ok(())
    })
}

/// Commits via `synoe_submit`, claims handoff, verifies single-repo root binding, and dispatches.
#[allow(clippy::too_many_arguments)]
pub fn run_commit_and_dispatch<G, A>(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    run_id: &str,
    submit_commit: &Value,
    policy_ref: &str,
    axon_phase_intent: &Value,
    estimated_tokens: u64,
    now_sec: u64,
    mut with_gov: G,
    mut with_axon: A,
) -> Result<MasterRunRecord, MasterError>
where
    G: FnMut(
        &dyn Fn(&GovernanceMcpClient) -> Result<Value, MasterError>,
    ) -> Result<Value, MasterError>,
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
    let req_sha = validate_synoe_submit_whitelist(submit_commit)?;
    validate_submit_matches_auth(&run, registry, submit_commit)?;
    let idem_key = submit_commit["idempotency_key"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let in_flight = matches!(
        run.control_state,
        ControlState::QueuedLocal | ControlState::Claimed | ControlState::Running
    );
    if let Some(existing_run) =
        store.check_or_record_submit_idempotency(&idem_key, &req_sha, run_id)?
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
    let commit_clone = submit_commit.clone();
    let commit_out = with_gov(&|g| g.synoe_submit(commit_clone.clone()))?;
    let gov_run_id = commit_out
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or(run_id);
    if gov_run_id != run_id {
        store.map_external_run_id(gov_run_id, run_id)?;
    }

    store.update_run(run_id, |r| {
        r.idempotency_key = Some(idem_key.clone());
        r.request_sha256 = Some(req_sha.clone());
        r.budget.reserved_tokens = r.budget.reserved_tokens.saturating_add(estimated_tokens);
        r.control_state = ControlState::QueuedLocal;
        r.execution_state = ExecutionState::QueuedLocal;
        r.updated_at_sec = now_sec;
        Ok(())
    })?;

    let owner = registry.owner_id.clone();
    let claim_out = with_gov(&|g| g.claim(&req_sha, &owner, policy_ref))?;
    let claim_ref = claim_out
        .get("claim_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| MasterError::Blocked("claim response missing claim_ref".into()))?
        .to_string();
    let phase_ref = claim_out
        .get("phase_ref")
        .and_then(Value::as_str)
        .unwrap_or("phase_locked")
        .to_string();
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
    let auth_check = with_axon(&|a| {
        a.verify_single_repo_binding(&proj, &expected_root)?;
        Ok(AxonDispatchResult::SyncTerminal {
            output: Value::Null,
        })
    });
    auth_check?;

    let dispatch_res = with_axon(&|a| a.submit_phase(&validated_phase))?;
    let (updated, obs_ref) = match dispatch_res {
        AxonDispatchResult::SyncTerminal { output } => {
            let u = store.update_run(run_id, |r| {
                r.control_state = ControlState::CompletedUnverified;
                r.execution_state = ExecutionState::ExecutionTerminal;
                r.budget.reserved_tokens = 0;
                record_terminal_usage(r, &output, "axon_sync_terminal");
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            (u, "obs_sync_terminal")
        }
        AxonDispatchResult::AsyncAccepted { job_id, .. } => {
            let u = store.update_run(run_id, |r| {
                r.external_job_id = Some(job_id);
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

    let binding = updated.binding.clone();
    let ev_id = format!("ev_obs_{run_id}_{now_sec}");
    let _ = with_gov(&|g| g.observe(&binding, &claim_ref, &ev_id, 0, obs_ref));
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

/// Records terminal token usage or explicitly marks cost unknown if `tokens_used` is absent.
pub fn record_terminal_usage(run: &mut MasterRunRecord, output: &Value, source_tag: &str) {
    if let Some(tok) = output.get("tokens_used").and_then(Value::as_u64) {
        run.budget.spent_tokens = run.budget.spent_tokens.saturating_add(tok);
    } else {
        run.budget.unknown_cost_present = true;
        let item = format!(
            "{source_tag}_tokens_missing:{}:{}",
            run.binding.run_id, run.binding.attempt_id
        );
        if !run.budget.unknown_items.contains(&item) {
            run.budget.unknown_items.push(item);
        }
    }
}
