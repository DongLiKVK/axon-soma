//! Strict parser for `axon.handoff/1` (`synoeProjection`) dispatch receipts and poll results.
//!
//! Classifies outcomes cleanly into 6 distinct states without ever fabricating `jobId` on
//! `direct_return`, treating `dispatch_unknown`/`failed`/`stopped` with `jobId` as accepted,
//! or coercing `knownSpentFloor` / `costKnown == false` into a known total cost.

use serde_json::Value;

use crate::synoe_master::types::{MasterError, RunBinding};

/// Six mutually exclusive outcomes extracted from an `axon.handoff/1` receipt or poll result.
#[derive(Debug, Clone, PartialEq)]
pub enum AxonHandoffOutcome {
    Accepted {
        job_id: String,
        meta: AxonReceiptMeta,
    },
    Running {
        job_id: Option<String>,
        meta: AxonReceiptMeta,
    },
    DispatchUnknown {
        job_id: Option<String>,
        diagnostic: String,
        meta: AxonReceiptMeta,
    },
    CompletedUnverified {
        job_id: Option<String>,
        meta: AxonReceiptMeta,
    },
    TerminalFailed {
        job_id: Option<String>,
        meta: AxonReceiptMeta,
    },
    TerminalStopped {
        job_id: Option<String>,
        meta: AxonReceiptMeta,
    },
}

/// Verified usage, executor, and degradation metadata extracted from `synoeProjection`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxonReceiptMeta {
    pub known_spent_floor: u64,
    pub reserved_tokens: u64,
    pub usage_complete: bool,
    pub cost_known: bool,
    pub unknown_reason: Option<String>,
    pub observation_degraded: bool,
    pub executor_models: Vec<String>,
    pub execution_path: String,
}

impl AxonReceiptMeta {
    /// Returns `true` when unknown cost must stay flagged on the run budget.
    #[must_use]
    pub fn has_unknown_cost(&self) -> bool {
        !self.cost_known || !self.usage_complete || self.unknown_reason.is_some()
    }
}

/// Validates and parses an `axon.handoff/1` (`synoeProjection`) envelope.
pub fn parse_axon_handoff_receipt(
    raw: &Value,
    expected_binding: &RunBinding,
    expected_root_fp: Option<&str>,
) -> Result<AxonHandoffOutcome, MasterError> {
    let proj = raw
        .get("synoeProjection")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MasterError::Blocked("axon receipt missing synoeProjection object".into())
        })?;

    if proj.get("schemaVersion").and_then(Value::as_str) != Some("axon.handoff/1") {
        return Err(MasterError::Blocked(
            "synoeProjection.schemaVersion must be 'axon.handoff/1'".into(),
        ));
    }
    if proj.get("autoMerged").and_then(Value::as_bool) != Some(false) {
        return Err(MasterError::Unauthorized(
            "synoeProjection.autoMerged must be false".into(),
        ));
    }
    if proj.get("independentReviewIssued").and_then(Value::as_bool) != Some(false) {
        return Err(MasterError::Unauthorized(
            "synoeProjection.independentReviewIssued must be false".into(),
        ));
    }

    // Validate 7-field camelCase binding (including rootFingerprint).
    let b = proj
        .get("binding")
        .and_then(Value::as_object)
        .ok_or_else(|| MasterError::Blocked("synoeProjection missing binding".into()))?;
    for (k, exp) in [
        ("project", expected_binding.project.as_str()),
        ("goalId", expected_binding.goal_id.as_str()),
        ("runId", expected_binding.run_id.as_str()),
        ("attemptId", expected_binding.attempt_id.as_str()),
        ("baselineCommit", expected_binding.baseline_commit.as_str()),
    ] {
        let got = b.get(k).and_then(Value::as_str).unwrap_or("");
        if got != exp {
            return Err(MasterError::Conflict(format!(
                "synoeProjection.binding.{k} mismatch: expected '{exp}', got '{got}'"
            )));
        }
    }
    let epoch = b
        .get("epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| MasterError::Blocked("synoeProjection.binding missing epoch".into()))?;
    if epoch != expected_binding.epoch {
        return Err(MasterError::Conflict(format!(
            "synoeProjection.binding.epoch mismatch: expected {}, got {epoch}",
            expected_binding.epoch
        )));
    }
    let reported_fp = b
        .get("rootFingerprint")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            MasterError::Blocked("synoeProjection.binding missing rootFingerprint".into())
        })?;
    if let Some(exp_fp) = expected_root_fp
        && !reported_fp.eq_ignore_ascii_case(exp_fp)
    {
        return Err(MasterError::Conflict(
            "synoeProjection.binding.rootFingerprint mismatch".into(),
        ));
    }

    let recon = proj
        .get("reconciliation")
        .and_then(Value::as_object)
        .ok_or_else(|| MasterError::Blocked("synoeProjection missing reconciliation".into()))?;
    let acceptance_state = recon
        .get("acceptanceState")
        .and_then(Value::as_str)
        .unwrap_or("");
    let obs_degraded = recon
        .get("observationDegraded")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || raw
            .get("reconciliation")
            .and_then(|r| r.get("observationDegraded"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let execution_path = recon
        .get("executionPath")
        .or_else(|| raw.get("executionPath"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if execution_path.is_empty() {
        return Err(MasterError::Blocked(
            "synoeProjection missing reconciliation.executionPath".into(),
        ));
    }

    let usage = proj
        .get("usage")
        .and_then(Value::as_object)
        .ok_or_else(|| MasterError::Blocked("synoeProjection missing usage object".into()))?;
    let known_spent_floor = usage
        .get("knownSpentFloor")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reserved_tokens = usage
        .get("reservedTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usage_complete = usage
        .get("usageComplete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cost_known = usage
        .get("costKnown")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let unknown_reason = usage
        .get("unknownReason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let executor_models = proj
        .get("executor")
        .and_then(|e| e.get("workerModels"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MasterError::Blocked("synoeProjection missing executor.workerModels".into())
        })?
        .iter()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();

    let meta = AxonReceiptMeta {
        known_spent_floor,
        reserved_tokens,
        usage_complete,
        cost_known,
        unknown_reason,
        observation_degraded: obs_degraded,
        executor_models,
        execution_path: execution_path.clone(),
    };

    let state = proj.get("state").and_then(Value::as_str).unwrap_or("");
    let raw_status = raw.get("status").and_then(Value::as_str).unwrap_or("");
    let job_id = raw
        .get("jobId")
        .or_else(|| recon.get("jobId"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from);

    // Never treat dispatch_unknown / failed / stopped with jobId as accepted!
    if state == "dispatch_unknown"
        || acceptance_state == "unknown"
        || raw_status == "dispatch_unknown"
    {
        return Ok(AxonHandoffOutcome::DispatchUnknown {
            job_id,
            diagnostic: "axon reported dispatch_unknown/acceptanceState=unknown".into(),
            meta,
        });
    }
    if state == "failed" || raw_status == "failed" {
        return Ok(AxonHandoffOutcome::TerminalFailed { job_id, meta });
    }
    if state == "stopped" || raw_status == "stopped" {
        return Ok(AxonHandoffOutcome::TerminalStopped { job_id, meta });
    }
    if state == "completed_unverified"
        || (execution_path == "direct_return" && raw_status == "completed" && job_id.is_none())
    {
        if execution_path == "direct_return" && job_id.is_some() {
            return Err(MasterError::Blocked(
                "direct_return receipt must not fabricate a jobId".into(),
            ));
        }
        return Ok(AxonHandoffOutcome::CompletedUnverified { job_id, meta });
    }
    if state == "accepted" && acceptance_state == "accepted" {
        let Some(jid) = job_id else {
            return Err(MasterError::Blocked(
                "async accepted receipt missing non-empty jobId".into(),
            ));
        };
        return Ok(AxonHandoffOutcome::Accepted { job_id: jid, meta });
    }
    if state == "running" {
        return Ok(AxonHandoffOutcome::Running { job_id, meta });
    }

    Ok(AxonHandoffOutcome::DispatchUnknown {
        job_id,
        diagnostic: format!(
            "unrecognized axon.handoff/1 state='{state}' status='{raw_status}' acceptance='{acceptance_state}'"
        ),
        meta,
    })
}
