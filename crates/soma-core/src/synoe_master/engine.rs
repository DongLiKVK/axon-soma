//! Synoe Master Host orchestration facade delegating dispatch, polling, remediation, and verdicts.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::json;

use crate::synoe_master::clients::{AxonPhaseClient, GovernanceMcpClient};
use crate::synoe_master::dispatch::{run_commit_and_dispatch, run_preview_plan};
pub use crate::synoe_master::engine_requests::{
    IntakeGoalRequest, LateReceiptRequest, PlanPreviewRequest, SubmitAndDispatchRequest,
};
use crate::synoe_master::line_client::LocalLineJsonClient;
pub use crate::synoe_master::polling::InboxPollResult;
use crate::synoe_master::polling::{run_poll_inbox, run_poll_run};
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::remediation::{
    PreacceptActionResult, PreacceptRequest, run_preaccept_and_remediate,
};
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    ControlState, DecisionState, ExecutionState, IndependentVerdict, MasterError, MasterHostStatus,
    MasterRunRecord, NotificationRecord, RunEventRecord,
};
use crate::synoe_master::validation::{validate_goal_id, validate_run_id};
use crate::synoe_master::verdict::{
    BindCandidateRequest, bind_candidate, record_independent_verdict,
};

/// Stateful host coordinating durable state, trusted registry, and out-of-process clients.
#[derive(Debug)]
pub struct SynoeMasterHost {
    store: Arc<MasterStore>,
    registry: TrustedServiceRegistry,
    gov_client: Mutex<Option<GovernanceMcpClient>>,
    axon_client: Mutex<Option<AxonPhaseClient>>,
    line_client: LocalLineJsonClient,
}

impl SynoeMasterHost {
    /// Opens durable host state under `<data_dir>/synoe_master/`.
    pub fn open(data_dir: &Path, registry: TrustedServiceRegistry) -> Result<Self, MasterError> {
        Ok(Self {
            store: Arc::new(MasterStore::open(data_dir)?),
            registry,
            gov_client: Mutex::new(None),
            axon_client: Mutex::new(None),
            line_client: LocalLineJsonClient,
        })
    }

    /// Returns a reference to the underlying durable store.
    #[must_use]
    pub fn store(&self) -> &MasterStore {
        &self.store
    }

    /// Returns host delivery mode, reopen lock status, and missing integrations.
    #[must_use]
    pub fn status(&self) -> MasterHostStatus {
        let snap = self.store.snapshot();
        let active_run_count = snap
            .runs
            .values()
            .filter(|r| r.control_state.is_active())
            .count();
        let mut missing = self.registry.missing_integrations();
        if let Some(gov) = self.gov_client.lock().as_ref() {
            missing.extend(
                gov.missing_capabilities()
                    .into_iter()
                    .map(|c| format!("governance_mcp:{c}")),
            );
        }
        if let Some(axon) = self.axon_client.lock().as_ref() {
            missing.extend(
                axon.missing_capabilities()
                    .into_iter()
                    .map(|c| format!("axon_mcp:{c}")),
            );
        }
        let mut extra_diagnostics = BTreeMap::new();
        extra_diagnostics.insert("auto_merge".into(), "disabled".into());
        MasterHostStatus {
            delivery_mode: "catch_up_on_open".into(),
            offline_push_supported: false,
            reopen_readonly: snap.reopen_readonly,
            reopen_reason: snap.reopen_reason,
            missing_integrations: missing,
            active_run_count,
            total_run_count: snap.runs.len(),
            pending_notifications: snap.notifications.len(),
            inbox_cursor: snap.inbox_cursor,
            extra_diagnostics,
        }
    }

    /// Lists all persisted runs.
    #[must_use]
    pub fn list_runs(&self) -> Vec<MasterRunRecord> {
        self.store.snapshot().runs.into_values().collect()
    }

    /// Fetches a single run record by `run_id`.
    pub fn get_run(&self, run_id: &str) -> Result<MasterRunRecord, MasterError> {
        self.store.get_run(run_id)
    }

    /// Lists all persisted deduplicated notifications.
    #[must_use]
    pub fn list_notifications(&self) -> Vec<NotificationRecord> {
        self.store.snapshot().notifications
    }

    /// Returns committed run events strictly after `since_seq`.
    pub fn events_since(
        &self,
        run_id: &str,
        since_seq: u64,
    ) -> Result<Vec<RunEventRecord>, MasterError> {
        self.store.events_since(run_id, since_seq)
    }

    /// Clears read-only recovery lock after explicit operator confirmation.
    pub fn confirm_reopen(
        &self,
        confirmed_by: &str,
        _note: Option<String>,
        _now_sec: u64,
    ) -> Result<MasterHostStatus, MasterError> {
        self.store.confirm_reopen(confirmed_by)?;
        Ok(self.status())
    }

    /// Registers a new goal run (`S1`) enforcing single active chain per `(project, goal_id)`.
    pub fn intake_goal(
        &self,
        req: IntakeGoalRequest,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        self.store.ensure_writable()?;
        validate_goal_id(&req.goal_id)?;
        validate_run_id(&req.run_id)?;
        let Some(auth) = self.registry.authorized_projects.get(&req.project) else {
            return Err(MasterError::Unauthorized(format!(
                "project '{}' not authorized",
                req.project
            )));
        };
        if req.baseline_commit != auth.baseline_commit {
            return Err(MasterError::Conflict(format!(
                "baseline_commit mismatch for '{}'",
                req.project
            )));
        }
        if req.budget.is_expired(now_sec) {
            return Err(MasterError::Expired(format!(
                "budget already expired at {}",
                req.budget.expires_at_sec
            )));
        }
        let run_id = req.run_id.clone();
        let record = req.into_accepted_record(self.registry.missing_integrations(), now_sec);
        self.store
            .insert_new_run(record.clone(), &self.registry.owner_id, now_sec)?;
        let _ = self.store.record_event(
            &run_id,
            &format!("ev_goal_accepted_{run_id}"),
            0,
            record.binding.clone(),
            "goal.accepted",
            json!({ "source": record.source }),
            now_sec,
        );
        Ok(record)
    }

    /// Executes S2 plan preview without queuing execution.
    pub fn preview_plan(
        &self,
        run_id: &str,
        req: PlanPreviewRequest,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        run_preview_plan(
            &self.store,
            &self.registry,
            &self.line_client,
            run_id,
            &req.source_ref,
            &req.scope_ref,
            &req.budget_ref,
            &req.pool_ref,
            &req.cohort_ref,
            req.model_lock.as_deref(),
            &req.query,
            &req.submit_preview,
            now_sec,
            |f| self.with_gov(f),
        )
    }

    /// Commits via `synoe_submit`, claims, validates `axon_phase`, verifies repo root, and dispatches.
    pub fn commit_and_dispatch(
        &self,
        run_id: &str,
        req: SubmitAndDispatchRequest,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        run_commit_and_dispatch(
            &self.store,
            &self.registry,
            run_id,
            &req.submit_commit,
            &req.policy_ref,
            &req.axon_phase_intent,
            req.estimated_tokens,
            now_sec,
            |f| self.with_gov(f),
            |f| self.with_axon(f),
        )
    }

    /// Bounded `inbox_since` poll persisting notifications before cursor advancement.
    pub fn poll_inbox(&self, limit: u64, now_sec: u64) -> Result<InboxPollResult, MasterError> {
        run_poll_inbox(&self.store, &self.registry, limit, now_sec, |f| {
            self.with_gov(f)
        })
    }

    /// Polls `synoe_watch` and (if accepted) `axon_job_status`.
    pub fn poll_run(&self, run_id: &str, now_sec: u64) -> Result<MasterRunRecord, MasterError> {
        run_poll_run(
            &self.store,
            &self.registry,
            run_id,
            now_sec,
            |f| self.with_gov(f),
            |f| self.with_axon(f),
        )
    }

    /// Binds a candidate SHA-256 on a run (invalidating old approvals on change).
    pub fn bind_candidate(
        &self,
        run_id: &str,
        req: BindCandidateRequest,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        self.store
            .ensure_lease_owner(run_id, &self.registry.owner_id)?;
        bind_candidate(&self.store, run_id, req, now_sec)
    }

    /// Runs Lydi preaccept and bounded remediation flow (`S4`).
    pub fn run_preaccept_and_remediate(
        &self,
        run_id: &str,
        req: PreacceptRequest,
        now_sec: u64,
    ) -> Result<PreacceptActionResult, MasterError> {
        run_preaccept_and_remediate(
            &self.store,
            &self.registry,
            &self.line_client,
            run_id,
            req,
            now_sec,
        )
    }

    /// Records a verified independent review verdict (`S5`).
    pub fn record_independent_verdict(
        &self,
        run_id: &str,
        verdict: IndependentVerdict,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        record_independent_verdict(&self.store, &self.registry, run_id, verdict, now_sec)
    }

    /// Revokes run authorization immediately and transitions to terminal `Stopped`.
    pub fn revoke_authorization(
        &self,
        run_id: &str,
        reason: &str,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        let updated = self.store.update_run(run_id, |r| {
            r.revoked = true;
            r.revocation_reason = Some(reason.to_string());
            r.control_state = ControlState::Stopped;
            r.execution_state = ExecutionState::Stopped;
            r.decision_state = DecisionState::UserStopped;
            r.blocked_reason = Some(format!("revoked: {reason}"));
            r.updated_at_sec = now_sec;
            Ok(())
        })?;
        let _ = self.store.record_event(
            run_id,
            &format!("ev_revoked_{run_id}_{now_sec}"),
            0,
            updated.binding.clone(),
            "authorization.revoked",
            json!({ "reason": reason }),
            now_sec,
        );
        Ok(updated)
    }

    /// Reconciles late usage/cost receipts ONLY; never resurrects a terminal/stopped run.
    pub fn reconcile_late_receipt(
        &self,
        run_id: &str,
        req: LateReceiptRequest,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        let updated = self.store.update_run(run_id, |r| {
            r.budget.spent_tokens = r.budget.spent_tokens.saturating_add(req.tokens_delta);
            r.budget.spent_cost_micros = r
                .budget
                .spent_cost_micros
                .saturating_add(req.cost_micros_delta);
            for item in &req.resolved_unknown_items {
                r.budget.unknown_items.retain(|u| u != item);
            }
            if r.budget.unknown_items.is_empty() {
                r.budget.unknown_cost_present = false;
            }
            r.updated_at_sec = now_sec;
            Ok(())
        })?;
        let _ = self.store.record_event(
            run_id,
            &req.event_id,
            0,
            updated.binding.clone(),
            "receipt.late_reconciled",
            json!({ "tokens_delta": req.tokens_delta, "cost_micros_delta": req.cost_micros_delta }),
            now_sec,
        );
        Ok(updated)
    }

    /// Gracefully shuts down active MCP clients and marks store cleanly shut down.
    pub fn shutdown(&self) {
        if let Some(gov) = self.gov_client.lock().take() {
            gov.shutdown();
        }
        if let Some(axon) = self.axon_client.lock().take() {
            axon.shutdown();
        }
        let _ = self.store.mark_clean_shutdown();
    }

    fn with_gov<T>(
        &self,
        f: &dyn Fn(&GovernanceMcpClient) -> Result<T, MasterError>,
    ) -> Result<T, MasterError> {
        let mut guard = self.gov_client.lock();
        if guard.is_none() {
            let cfg = self.registry.governance_mcp.as_ref().ok_or_else(|| {
                MasterError::Blocked("missing integration: governance_mcp".into())
            })?;
            *guard = Some(GovernanceMcpClient::connect(cfg)?);
        }
        f(guard.as_ref().expect("initialized"))
    }

    fn with_axon<T>(
        &self,
        f: &dyn Fn(&AxonPhaseClient) -> Result<T, MasterError>,
    ) -> Result<T, MasterError> {
        let mut guard = self.axon_client.lock();
        if guard.is_none() {
            let cfg = self
                .registry
                .axon_mcp
                .as_ref()
                .ok_or_else(|| MasterError::Blocked("missing integration: axon_mcp".into()))?;
            *guard = Some(AxonPhaseClient::connect(cfg)?);
        }
        f(guard.as_ref().expect("initialized"))
    }
}
