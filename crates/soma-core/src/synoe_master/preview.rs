//! S2 plan preview routing strictly through `governance_handoff` (`op: "synoe_submit"`,
//! `mode: "preview"`). Saves authoritative `request_sha256` without requiring `phase_ref` yet.

use serde_json::{Value, json};

use crate::synoe_master::dispatch::{ensure_active_auth, validate_submit_matches_auth};
use crate::synoe_master::handoff_client::GovernanceHandoffClient;
use crate::synoe_master::line_client::LocalLineJsonClient;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{AdapterStatus, ControlState, MasterError, MasterRunRecord};
use crate::synoe_master::validation::{
    validate_ref_id, validate_sha256_hex, validate_synoe_submit_whitelist,
};

/// Executes S2 plan preview without queuing any execution.
#[allow(clippy::too_many_arguments)]
pub fn run_preview_plan(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    line_client: &LocalLineJsonClient,
    handoff_client: &GovernanceHandoffClient,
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
) -> Result<MasterRunRecord, MasterError> {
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
    let _local_sha = validate_synoe_submit_whitelist(submit_preview)?;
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

    let handoff_cfg = registry
        .handoff_for_project(&run.binding.project)
        .ok_or_else(|| MasterError::Blocked("missing integration: governance_handoff".into()))?;
    let caps = handoff_client.capabilities(handoff_cfg)?;
    if !caps.supported_ops.is_empty() && !caps.supported_ops.iter().any(|o| o == "synoe_submit") {
        return Err(MasterError::Blocked(
            "governance_handoff does not advertise synoe_submit capability".into(),
        ));
    }

    let preview_resp =
        handoff_client.synoe_submit(handoff_cfg, &run.binding, submit_preview.clone())?;
    if preview_resp.status != AdapterStatus::Ok {
        return Err(MasterError::Blocked(format!(
            "governance_handoff preview blocked: {:?}",
            preview_resp.errors
        )));
    }
    let preview_out = preview_resp.output.ok_or_else(|| {
        MasterError::Blocked("governance_handoff preview returned empty output".into())
    })?;
    if preview_out.get("queued").and_then(Value::as_bool) == Some(true)
        || preview_out.get("state").and_then(Value::as_str) == Some("queued_local")
    {
        return Err(MasterError::Conflict(
            "governance_handoff preview must never queue work".into(),
        ));
    }
    let auth_sha = preview_out
        .get("request_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MasterError::Blocked("preview response missing authoritative request_sha256".into())
        })?
        .to_string();
    validate_sha256_hex(&auth_sha)?;

    // Preview does NOT assume `phase_ref` exists yet; it is returned by `claim`.
    let phase_ref = preview_out
        .get("phase_ref")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from);
    if let Some(ref pr) = phase_ref {
        validate_ref_id(pr)?;
    }

    store.update_run(run_id, |r| {
        r.enra_advisory = enra_advisory;
        r.cote_advisory = cote_advisory;
        r.latest_plan = Some(plan_out);
        r.open_questions = open_questions;
        r.request_sha256 = Some(auth_sha);
        r.phase_ref = phase_ref;
        r.approved_plan_summary = Some(preview_out);
        r.control_state = ControlState::PlanPreviewed;
        r.missing_integrations = registry.missing_integrations();
        r.updated_at_sec = now_sec;
        Ok(())
    })
}
