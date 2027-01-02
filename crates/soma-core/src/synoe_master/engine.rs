//! Synoe Master Host orchestration facade delegating preview, dispatch, polling,
//! remediation, independent credential verification, and atomic late-receipt reconciliation.

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::synoe_master::axon_client::AxonPhaseClient;
use crate::synoe_master::clients::GovernanceMcpClient;
use crate::synoe_master::dispatch::run_commit_and_dispatch;
pub use crate::synoe_master::engine_requests::{
    IntakeGoalRequest, LateReceiptRequest, PlanPreviewRequest, SubmitAndDispatchRequest,
};
use crate::synoe_master::handoff_client::GovernanceHandoffClient;
use crate::synoe_master::line_client::LocalLineJsonClient;
pub use crate::synoe_master::polling::InboxPollResult;
use crate::synoe_master::polling::{
    run_catch_up_inbox_once, run_poll_inbox_for_project, run_poll_run,
    run_reinspect_quarantined_inbox,
};
use crate::synoe_master::preview::run_preview_plan;
use crate::synoe_master::reconciliation::{
    build_host_status, run_inspect_review_evidence, run_reconcile_late_receipt,
    run_revoke_authorization,
};
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::remediation::{
    PreacceptActionResult, PreacceptRequest, run_preaccept_and_remediate,
};
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    IndependentVerdict, MasterError, MasterHostStatus, MasterRunRecord, NotificationRecord,
    RunEventRecord,
};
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
    handoff_client: GovernanceHandoffClient,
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
            handoff_client: GovernanceHandoffClient,
            line_client: LocalLineJsonClient,
        })
    }

    /// Returns a reference to the underlying durable store.
    #[must_use]
    pub fn store(&self) -> &MasterStore {
        &self.store
    }

    /// Returns host delivery mode, reopen lock status, per-project cursors, and missing services.
    #[must_use]
    pub fn status(&self) -> MasterHostStatus {
        let mut extra = Vec::new();
        if let Some(gov) = self.gov_client.lock().as_ref() {
            extra.extend(
                gov.missing_capabilities()
                    .into_iter()
                    .map(|c| format!("governance_mcp:{c}")),
            );
        }
        if let Some(axon) = self.axon_client.lock().as_ref() {
            extra.extend(
                axon.missing_capabilities()
                    .into_iter()
                    .map(|c| format!("axon_mcp:{c}")),
            );
        }
        build_host_status(&self.store, &self.registry, extra)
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
        req.validate(&self.registry, now_sec)?;
        let run_id = req.run_id.clone();
        let record = req.into_accepted_record(self.registry.missing_integrations(), now_sec);
        self.store
            .insert_new_run(record.clone(), &self.registry.owner_id, now_sec)?;
        self.store.record_event(
            &run_id,
            &format!("ev_goal_accepted_{run_id}"),
            0,
            record.binding.clone(),
            "goal.accepted",
            json!({ "source": record.source }),
            now_sec,
        )?;
        Ok(record)
    }

    /// Executes S2 plan preview via `governance_handoff` without queuing execution.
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
            &self.handoff_client,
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
        )
    }

    /// Commits via `governance_handoff`, claims with `binding`, validates & dispatches `axon_phase`.
    pub fn commit_and_dispatch(
        &self,
        run_id: &str,
        req: SubmitAndDispatchRequest,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        run_commit_and_dispatch(
            &self.store,
            &self.registry,
            &self.handoff_client,
            run_id,
            &req.submit_commit,
            &req.policy_ref,
            &req.axon_phase_intent,
            req.estimated_tokens,
            now_sec,
            |f| self.with_axon(f),
        )
    }

    /// Bounded global `inbox_since` poll via `governance_handoff`.
    pub fn poll_inbox(&self, limit: u64, now_sec: u64) -> Result<InboxPollResult, MasterError> {
        run_poll_inbox_for_project(
            &self.store,
            &self.registry,
            &self.handoff_client,
            None,
            limit,
            now_sec,
        )
    }

    /// Bounded per-project `inbox_since` poll with independent cursor tracking.
    pub fn poll_inbox_for_project(
        &self,
        project: &str,
        limit: u64,
        now_sec: u64,
    ) -> Result<InboxPollResult, MasterError> {
        run_poll_inbox_for_project(
            &self.store,
            &self.registry,
            &self.handoff_client,
            Some(project),
            limit,
            now_sec,
        )
    }

    /// Safely reinspects quarantined inbox items (preserving audit records, promoting valid ones).
    pub fn reinspect_quarantined_inbox(
        &self,
        project: Option<&str>,
        now_sec: u64,
    ) -> Result<usize, MasterError> {
        run_reinspect_quarantined_inbox(&self.store, &self.registry, project, now_sec)
    }

    /// Safe single catch-up read from an explicit cursor without resetting stored cursors.
    pub fn catch_up_inbox_once(
        &self,
        project: Option<&str>,
        from_cursor: u64,
        limit: u64,
        now_sec: u64,
    ) -> Result<InboxPollResult, MasterError> {
        run_catch_up_inbox_once(
            &self.store,
            &self.registry,
            &self.handoff_client,
            project,
            from_cursor,
            limit,
            now_sec,
        )
    }

    /// Read-only `synoe_review` query distinguishing checked vs awaiting independent review.
    pub fn inspect_review_evidence(
        &self,
        project: &str,
        candidate_sha256: &str,
    ) -> Result<Value, MasterError> {
        run_inspect_review_evidence(&self.registry, project, candidate_sha256, |f| {
            self.with_gov(f)
        })
    }

    /// Polls `synoe_watch` and (if non-terminal) `axon_job_status`.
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

    /// Binds a candidate SHA-256 on a run (invalidating old preaccept & approvals on change).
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

    /// Records a verified independent review verdict backed by a host-locked credential file.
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
        run_revoke_authorization(&self.store, run_id, reason, now_sec)
    }

    /// Atomically deduplicates and reconciles late cost receipts (never resurrects terminal state).
    pub fn reconcile_late_receipt(
        &self,
        run_id: &str,
        req: LateReceiptRequest,
        now_sec: u64,
    ) -> Result<MasterRunRecord, MasterError> {
        run_reconcile_late_receipt(&self.store, &self.registry, run_id, req, now_sec)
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
