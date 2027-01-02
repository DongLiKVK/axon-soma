//! Pre-acceptance evaluation (`preaccept-v1-draft`) and bounded remediation routing.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::synoe_master::line_client::LocalLineJsonClient;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    AdapterStatus, ControlState, DecisionState, ExecutionState, LocalRemediationOrder, MasterError,
    MasterRunRecord, ReviewState, RunSource,
};
use crate::synoe_master::validation::validate_ref_id;

/// Request to run Lydi `preaccept` (and optionally trigger Ortu `replan` or emit a local order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreacceptRequest {
    pub manifest_ref: String,
    pub criteria_ref: String,
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub previous_findings_ref: Option<String>,
    pub plan_ref: String,
    pub findings_ref: String,
    #[serde(default)]
    pub history_ref: Option<String>,
    pub scope_ref: String,
    pub budget_ref: String,
}

/// Summary returned after evaluating Lydi pre-acceptance and remediation gates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreacceptActionResult {
    pub recommendation: String,
    pub run: MasterRunRecord,
    pub remediation_order: Option<LocalRemediationOrder>,
}

/// Runs Lydi `preaccept` and routes insufficient evidence, independent review handoff,
/// external local remediation order, or bounded autonomous Ortu `replan`.
pub fn run_preaccept_and_remediate(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    line_client: &LocalLineJsonClient,
    run_id: &str,
    req: PreacceptRequest,
    now_sec: u64,
) -> Result<PreacceptActionResult, MasterError> {
    store.ensure_writable()?;
    store.ensure_lease_owner(run_id, &registry.owner_id)?;
    let run = store.get_run(run_id)?;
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
    if run.binding.candidate_sha256.is_none() {
        return Err(MasterError::Blocked(
            "candidate_sha256 must be bound before preaccept".into(),
        ));
    }
    if !run.worktree_isolated {
        return Err(MasterError::Blocked(
            "preaccept requires isolated worktree verification".into(),
        ));
    }
    for r in [
        &req.manifest_ref,
        &req.criteria_ref,
        &req.plan_ref,
        &req.findings_ref,
        &req.scope_ref,
        &req.budget_ref,
    ] {
        validate_ref_id(r)?;
    }
    for r in &req.evidence_refs {
        validate_ref_id(r)?;
    }
    if let Some(prev) = &req.previous_findings_ref {
        validate_ref_id(prev)?;
    }
    if let Some(hist) = &req.history_ref {
        validate_ref_id(hist)?;
    }

    let lydi_cfg = registry
        .lydi
        .as_ref()
        .ok_or_else(|| MasterError::Blocked("missing integration: lydi".into()))?;
    let resp = line_client.call(
        lydi_cfg,
        "preaccept",
        &run.binding,
        json!({
            "manifest_ref": req.manifest_ref,
            "criteria_ref": req.criteria_ref,
            "evidence_refs": req.evidence_refs,
            "previous_findings_ref": req.previous_findings_ref,
        }),
    )?;
    if resp.status != AdapterStatus::Ok {
        let updated = block_run(
            store,
            run_id,
            format!("lydi preaccept blocked: {:?}", resp.errors),
            None,
            now_sec,
        )?;
        return Ok(PreacceptActionResult {
            recommendation: "blocked".into(),
            run: updated,
            remediation_order: None,
        });
    }

    let output = resp.output.unwrap_or(Value::Null);
    if output
        .get("independent_verdict_issued")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err(MasterError::Unauthorized(
            "preaccept must never set independent_verdict_issued=true".into(),
        ));
    }
    let rec = output
        .get("recommendation")
        .and_then(Value::as_str)
        .unwrap_or("insufficient_evidence")
        .to_string();
    let findings = output
        .get("findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    match rec.as_str() {
        "insufficient_evidence" => {
            let updated = store.update_run(run_id, |r| {
                r.latest_preaccept = Some(output);
                r.review_state = ReviewState::PreacceptInsufficientEvidence;
                r.control_state = ControlState::AwaitingPreaccept;
                r.blocked_reason = Some("insufficient_evidence: collect evidence only".into());
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            Ok(PreacceptActionResult {
                recommendation: rec,
                run: updated,
                remediation_order: None,
            })
        }
        "ready_for_independent_review" => {
            let updated = store.update_run(run_id, |r| {
                r.latest_preaccept = Some(output);
                r.review_state = ReviewState::AwaitingIndependentReview;
                r.control_state = ControlState::AwaitingIndependentReview;
                r.blocked_reason = None;
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            Ok(PreacceptActionResult {
                recommendation: rec,
                run: updated,
                remediation_order: None,
            })
        }
        "remediation_recommended" => handle_remediation(
            store,
            registry,
            line_client,
            run_id,
            &req,
            output,
            findings,
            now_sec,
        ),
        other => Err(MasterError::InvalidInput(format!(
            "unexpected preaccept recommendation '{other}'"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_remediation(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    line_client: &LocalLineJsonClient,
    run_id: &str,
    req: &PreacceptRequest,
    preaccept_output: Value,
    findings: Vec<Value>,
    now_sec: u64,
) -> Result<PreacceptActionResult, MasterError> {
    let run = store.get_run(run_id)?;
    let sig = finding_signature(&findings);
    let next_no_progress = if run.last_finding_signature.as_deref() == Some(sig.as_str()) {
        run.consecutive_same_cause_no_progress.saturating_add(1)
    } else {
        1
    };
    if next_no_progress >= 2 {
        let updated = store.update_run(run_id, |r| {
            r.latest_preaccept = Some(preaccept_output);
            r.review_state = ReviewState::PreacceptRemediationRecommended;
            r.control_state = ControlState::Blocked;
            r.decision_state = DecisionState::Blocked;
            r.last_finding_signature = Some(sig);
            r.consecutive_same_cause_no_progress = next_no_progress;
            r.blocked_reason =
                Some("stopped: 2 consecutive same-cause no-progress remediations".into());
            r.updated_at_sec = now_sec;
            Ok(())
        })?;
        return Ok(PreacceptActionResult {
            recommendation: "remediation_recommended".into(),
            run: updated,
            remediation_order: None,
        });
    }
    if run.remediation_count >= run.budget.max_remediations {
        let msg = format!(
            "stopped: remediation cap reached ({}/{})",
            run.remediation_count, run.budget.max_remediations
        );
        let updated = block_run(store, run_id, msg, Some(preaccept_output), now_sec)?;
        return Ok(PreacceptActionResult {
            recommendation: "remediation_recommended".into(),
            run: updated,
            remediation_order: None,
        });
    }
    if run.source == RunSource::External && !registry.has_return_channel(&run.binding.project) {
        let order = LocalRemediationOrder {
            order_id: format!("rem_{}", &Uuid::new_v4().simple().to_string()[..12]),
            binding: run.binding.clone(),
            findings,
            reason: "external delivery has no authorized return channel".into(),
            waiting_for_external: true,
            created_at_sec: now_sec,
        };
        let cloned = order.clone();
        let updated = store.update_run(run_id, |r| {
            r.latest_preaccept = Some(preaccept_output);
            r.review_state = ReviewState::PreacceptRemediationRecommended;
            r.control_state = ControlState::Blocked;
            r.decision_state = DecisionState::Blocked;
            r.last_finding_signature = Some(sig);
            r.consecutive_same_cause_no_progress = next_no_progress;
            r.remediation_orders.push(cloned);
            r.blocked_reason = Some("awaiting external remediation via local order".into());
            r.updated_at_sec = now_sec;
            Ok(())
        })?;
        return Ok(PreacceptActionResult {
            recommendation: "remediation_recommended".into(),
            run: updated,
            remediation_order: Some(order),
        });
    }
    if let Err(budget_reason) = run.budget.check_continuable(now_sec, 0) {
        let updated = block_run(
            store,
            run_id,
            budget_reason,
            Some(preaccept_output),
            now_sec,
        )?;
        return Ok(PreacceptActionResult {
            recommendation: "remediation_recommended".into(),
            run: updated,
            remediation_order: None,
        });
    }

    let ortu_cfg = registry
        .ortu
        .as_ref()
        .ok_or_else(|| MasterError::Blocked("missing integration: ortu".into()))?;
    let mut replan_binding = run.binding.clone();
    replan_binding.attempt_id = format!("att_{:02}", run.remediation_count.saturating_add(2));
    replan_binding.candidate_sha256 = None;
    let resp = line_client.call(
        ortu_cfg,
        "replan",
        &replan_binding,
        json!({
            "plan_ref": req.plan_ref,
            "findings_ref": req.findings_ref,
            "history_ref": req.history_ref,
            "scope_ref": req.scope_ref,
            "budget_ref": req.budget_ref,
        }),
    )?;
    if resp.status != AdapterStatus::Ok {
        return Err(MasterError::Blocked(format!(
            "ortu replan blocked: {:?}",
            resp.errors
        )));
    }
    let updated = store.update_run(run_id, |r| {
        r.latest_preaccept = Some(preaccept_output);
        r.latest_plan = resp.output;
        r.binding = replan_binding;
        r.independent_verdict = None;
        r.decision_packet = None;
        r.remediation_count = r.remediation_count.saturating_add(1);
        r.last_finding_signature = Some(sig);
        r.consecutive_same_cause_no_progress = next_no_progress;
        r.control_state = ControlState::Remediating;
        r.execution_state = ExecutionState::Idle;
        r.review_state = ReviewState::NotStarted;
        r.decision_state = DecisionState::Pending;
        r.blocked_reason = None;
        r.updated_at_sec = now_sec;
        Ok(())
    })?;
    Ok(PreacceptActionResult {
        recommendation: "remediation_recommended".into(),
        run: updated,
        remediation_order: None,
    })
}

fn block_run(
    store: &MasterStore,
    run_id: &str,
    reason: String,
    preaccept_output: Option<Value>,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    store.update_run(run_id, |r| {
        if let Some(out) = preaccept_output {
            r.latest_preaccept = Some(out);
            r.review_state = ReviewState::PreacceptRemediationRecommended;
        }
        r.control_state = ControlState::Blocked;
        r.decision_state = DecisionState::Blocked;
        r.blocked_reason = Some(reason);
        r.updated_at_sec = now_sec;
        Ok(())
    })
}

fn finding_signature(findings: &[Value]) -> String {
    let mut parts: Vec<String> = findings
        .iter()
        .map(|f| {
            format!(
                "{}:{}:{}",
                f.get("finding_id").and_then(Value::as_str).unwrap_or("?"),
                f.get("criterion_id").and_then(Value::as_str).unwrap_or("?"),
                f.get("severity").and_then(Value::as_str).unwrap_or("?"),
            )
        })
        .collect();
    parts.sort();
    parts.join("|")
}
