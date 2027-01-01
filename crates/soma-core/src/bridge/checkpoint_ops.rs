//! Checkpoint & rewind methods extracted from `bridge/session_ops.rs` (W4-B3).

use std::collections::BTreeMap;
use std::sync::Arc;

use axon_budget::{BudgetLedger, PrefixUsageCalibrator};
use axon_live_cut::{
    CompactionCircuitBreaker, CompactionLock, CutRuntimeState, DEFAULT_SHADOW_MAX_BYTES,
    ShadowVault,
};
use axon_observability::{
    CutUsageTracker, JsonlSpineDecisionsLog, JsonlTraceSink, TraceEventKind, TraceLevel, TraceSink,
};

use super::session_ops::validate_session_id;
use super::{ActiveSession, SessionBridge};
use crate::{
    BridgeEvent, ForkSessionRequest, PlanSessionState, RewindSessionRequest, RewindSessionResponse,
    SessionSummary, SomaError, WorkspaceCheckpoint, WorkspaceCheckpointStore,
};

impl SessionBridge {
    /// Lists content-addressed workspace checkpoints captured for `session_id`.
    pub fn list_checkpoints(
        &self,
        session_id: &str,
    ) -> Result<Vec<WorkspaceCheckpoint>, SomaError> {
        validate_session_id(session_id)?;
        let store = WorkspaceCheckpointStore::new(&self.config.data_dir, session_id)?;
        Ok(store.list_checkpoints()?)
    }

    /// Previews or executes a workspace rewind to `req.checkpoint_id`.
    pub fn rewind_session(
        &self,
        session_id: &str,
        req: RewindSessionRequest,
    ) -> Result<RewindSessionResponse, SomaError> {
        validate_session_id(session_id)?;
        let store = WorkspaceCheckpointStore::new(&self.config.data_dir, session_id)?;
        let ws = self.ops.workspace_root();
        if req.preview {
            let preview = store.preview_restore(&ws, &req.checkpoint_id)?;
            Ok(RewindSessionResponse {
                checkpoint_id: req.checkpoint_id,
                preview: true,
                restore_preview: Some(preview),
                restore_report: None,
            })
        } else {
            let report = store.restore_checkpoint(&ws, &req.checkpoint_id)?;
            self.emit(BridgeEvent::SessionRewound {
                session_id: session_id.to_string(),
                checkpoint_id: req.checkpoint_id.clone(),
            });
            Ok(RewindSessionResponse {
                checkpoint_id: req.checkpoint_id,
                preview: false,
                restore_preview: None,
                restore_report: Some(report),
            })
        }
    }

    /// Forks `session_id` up to `req.target_turn` into a new independent session ledger.
    pub fn fork_session(
        &self,
        session_id: &str,
        req: ForkSessionRequest,
    ) -> Result<SessionSummary, SomaError> {
        validate_session_id(session_id)?;
        validate_session_id(&req.new_session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let new_path = self
            .sessions_dir
            .join(format!("{}.jsonl", req.new_session_id));
        let mut sessions = self.sessions.write();
        if new_path.exists() || sessions.contains_key(&req.new_session_id) {
            return Err(SomaError::SessionAlreadyExists(req.new_session_id));
        }
        let (forked_ledger, view_mode, permission_mode, model_id, activated_tools) = {
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            self.clear_permission(&req.new_session_id)?;
            let forked =
                active
                    .ledger
                    .fork_up_to_turn(req.target_turn, &req.new_session_id, new_path)?;
            let model_id = forked.snapshot().model_id.clone();
            (
                forked,
                active.view_mode,
                match active.permission_mode {
                    crate::PermissionMode::FullAuto => crate::PermissionMode::SafeAuto,
                    mode => mode,
                },
                model_id,
                active.activated_tools.clone(),
            )
        };
        let mut trace = JsonlTraceSink::create_new(
            self.traces_dir
                .join(format!("{}.jsonl", req.new_session_id)),
            req.new_session_id.clone(),
        )?;
        // Even a fork without a subsequent turn needs a replayable trace after restart.
        trace.emit(
            TraceLevel::Info,
            req.timestamp_ms,
            TraceEventKind::Custom {
                name: "session.forked".into(),
                fields: BTreeMap::new(),
            },
        )?;
        let spine_log = JsonlSpineDecisionsLog::open_or_create(
            self.traces_dir
                .join(format!("{}.spine.jsonl", req.new_session_id)),
            req.new_session_id.clone(),
        )?;
        let shadow = ShadowVault::open(
            &self.config.data_dir,
            &req.new_session_id,
            DEFAULT_SHADOW_MAX_BYTES,
        )
        .ok();
        let mut budget = BudgetLedger::new(self.config.budget_limits.clone())
            .map_err(|err| SomaError::Budget(err.to_string()))?;
        if let Some(limit) = *self.hard_cost_usd_limit.read() {
            budget
                .set_hard_cost_usd_limit(Some(limit))
                .map_err(|err| SomaError::Budget(err.to_string()))?;
        }
        let mut active = ActiveSession {
            ledger: forked_ledger,
            trace,
            budget,
            shadow,
            cut_state: CutRuntimeState::default(),
            spine_log,
            cut_usage: CutUsageTracker::new(),
            view_mode,
            permission_mode,
            saved_permission: None,
            model_tier: axon_gateway::ModelTier::Executor,
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            pending_plan_review: None,
            pending_hook_contexts: Vec::new(),
            last_plan_id: None,
            calibrator: PrefixUsageCalibrator::new(axon_protocol::ContextWindowBudget::default()),
            last_model_id: model_id,
            compaction_lock: Arc::new(CompactionLock::new()),
            compaction_breaker: CompactionCircuitBreaker::default(),
            staged_annotations: Vec::new(),
            trajectory_events: Vec::new(),
            todos: Vec::new(),
            pending_question: None,
            plan_state: PlanSessionState::Idle,
            session_grants: Vec::new(),
            activated_tools,
            last_race_report: None,
            consecutive_tool_failures_by_name: BTreeMap::new(),
            initial_workspace_files_snapshot: None,
            initial_workspace_skeleton: None,
            frozen_prompt_model_id: None,
            resolved_tool_loading_mode: None,
            workspace_root: Some(super::session_meta::normalize_workspace_display(
                &self.ops.workspace_root(),
            )),
        };
        if permission_mode != crate::PermissionMode::SafeAuto {
            self.save_permission(&mut active, permission_mode, false)?;
        }
        let summary = active.summary();
        sessions.insert(req.new_session_id, active);
        drop(sessions);
        self.emit(BridgeEvent::SessionCreated {
            summary: summary.clone(),
        });
        Ok(summary)
    }
}
