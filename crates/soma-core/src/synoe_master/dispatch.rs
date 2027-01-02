//! Controlled `governance_handoff` commit (`preview_request_sha256`), `submit_run_id` mapping,
//! `claim`, immutable `handoff.json` verification, `axon.checked.phase/1` mapping,
//! `axon.handoff/1` 6-state parsing, and artifact-backed `observe` (`source_seq >= 1`).

use serde_json::{Value, json};

use crate::synoe_master::axon_client::{AxonDispatchResult, AxonPhaseClient};
use crate::synoe_master::axon_receipt::parse_axon_handoff_receipt;
use crate::synoe_master::axon_schema::map_phase_intent_to_schema;
pub use crate::synoe_master::dispatch_outcome::{apply_handoff_outcome, apply_receipt_meta};
use crate::synoe_master::handoff_artifact::{
    persist_observation_artifact, verify_immutable_handoff,
};
use crate::synoe_master::handoff_client::GovernanceHandoffClient;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    AdapterStatus, ControlState, DecisionState, ExecutionState, MasterError, MasterRunRecord,
};
use crate::synoe_master::validation::{
    validate_axon_phase_intent, validate_ref_id, validate_synoe_submit_whitelist,
};

/// Commits via `synoe_submit(mode=commit)`, claims using `submit_run_id`, verifies immutable
/// `handoff.json`, dispatches `axon_phase`, and persists/publishes `synoe.observation/1`.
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
    let handoff_cfg = registry
        .handoff_for_project(&run.binding.project)
        .ok_or_else(|| MasterError::Blocked("missing integration: governance_handoff".into()))?;

    let mut commit_input = submit_commit.clone();
    if let Some(obj) = commit_input.as_object_mut() {
        obj.insert(
            "preview_request_sha256".into(),
            Value::String(approved_sha.clone()),
        );
    }
    let commit_resp = handoff_client.synoe_submit(handoff_cfg, &run.binding, commit_input)?;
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
            "commit request_sha256 differs from preview digest".into(),
        ));
    }
    let submit_run_id = commit_out
        .get("submit_run_id")
        .or_else(|| commit_out.get("run_id"))
        .and_then(Value::as_str)
        .unwrap_or(run_id)
        .to_string();
    store.map_external_run_id(&submit_run_id, run_id)?;

    store.update_run(run_id, |r| {
        r.idempotency_key = Some(idem_key.clone());
        r.submit_run_id = Some(submit_run_id.clone());
        r.budget.reserved_tokens = r.budget.reserved_tokens.saturating_add(estimated_tokens);
        r.control_state = ControlState::QueuedLocal;
        r.execution_state = ExecutionState::QueuedLocal;
        r.updated_at_sec = now_sec;
        Ok(())
    })?;

    let mut submit_binding = run.binding.clone();
    submit_binding.run_id = submit_run_id.clone();
    let claim_resp = handoff_client.claim(
        handoff_cfg,
        &submit_binding,
        json!({ "request_sha256": approved_sha, "owner_id": registry.owner_id, "policy_ref": policy_ref }),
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
        .ok_or_else(|| MasterError::Blocked("claim response missing phase_ref".into()))?
        .to_string();

    // Verify immutable handoff.json SHA-256 and read-only guard before dispatching to Axon.
    let _handoff_verified = verify_immutable_handoff(
        registry,
        &run,
        &submit_run_id,
        &approved_sha,
        &phase_ref,
        &validated_phase,
    )?;

    store.update_run(run_id, |r| {
        r.claim_ref = Some(claim_ref.clone());
        r.phase_ref = Some(phase_ref.clone());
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

    let verified_fp = parking_lot::Mutex::new(String::new());
    let dispatch_res = with_axon(&|a| {
        let sb = a.verify_session_binding(&proj, &expected_root, &baseline)?;
        *verified_fp.lock() = sb.root_fingerprint.clone();
        let mapped =
            map_phase_intent_to_schema(&validated_phase, a.tool_schema("axon_phase"), &sb)?;
        a.submit_phase(&mapped)
    })?;
    let verified_fp = verified_fp.into_inner();

    let (obs_state, job_ids, known_tokens, updated) = match dispatch_res {
        AxonDispatchResult::TransportUnknown { diagnostic } => {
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
            ("dispatch_unknown", vec![], u.budget.spent_tokens, u)
        }
        AxonDispatchResult::Receipt(raw_val) => {
            let parsed = parse_axon_handoff_receipt(&raw_val, &run.binding, Some(&verified_fp))?;
            apply_handoff_outcome(store, run_id, parsed, now_sec)?
        }
    };

    let obs_seq = updated.next_observe_seq.max(1);
    let (obs_ref, _obs_path) = persist_observation_artifact(
        store.root_dir(),
        registry,
        &run.binding.project,
        &submit_run_id,
        obs_seq,
        obs_state,
        &job_ids,
        known_tokens,
    )?;
    let ev_id = format!("ev_obs_{run_id}_{obs_seq}");
    let obs_resp = handoff_client.observe(
        handoff_cfg,
        &submit_binding,
        &claim_ref,
        &ev_id,
        obs_seq,
        &obs_ref,
    )?;
    if obs_resp.status != AdapterStatus::Ok {
        let msg = format!("observe rejected: {:?}", obs_resp.errors);
        let _ = store.update_run(run_id, |rec| {
            rec.observation_gaps = rec.observation_gaps.saturating_add(1);
            rec.blocked_reason = Some(msg.clone());
            Ok(())
        });
        return Err(MasterError::Blocked(msg));
    }
    let obs_out = obs_resp.output.unwrap_or(Value::Null);
    if obs_out.get("stored").and_then(Value::as_bool) != Some(true) {
        return Err(MasterError::Blocked(
            "observe response did not confirm stored=true".into(),
        ));
    }
    let next_seq = obs_out
        .get("next_expected_source_seq")
        .and_then(Value::as_u64)
        .unwrap_or(obs_seq.saturating_add(1))
        .max(obs_seq.saturating_add(1));
    store.update_run(run_id, |rec| {
        rec.next_observe_seq = next_seq;
        Ok(())
    })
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
