use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axon_budget::{BudgetLedger, PrefixUsageCalibrator};
use axon_live_cut::{
    CompactionCircuitBreaker, CompactionLock, CutRuntimeState, DEFAULT_SHADOW_MAX_BYTES,
    ShadowVault,
};
use axon_observability::{
    CacheEconomicsSummary, CutUsageTracker, JsonlSpineDecisionsLog, JsonlTraceSink,
    RolloutAuditExport, TraceEventKind, TraceLevel, TraceSink,
};
use axon_protocol::ProtocolVersion;
use axon_session::{RolloutEvent, SessionLedger};
use uuid::Uuid;

use super::{ActiveSession, SessionBridge};
use crate::{
    AddDiffAnnotationRequest, AnswerUserQuestionRequest, AttachClientRequest, AttachedClient,
    BridgeEvent, CreateSessionRequest, DiffAnnotation, FeedAnnotationsRequest,
    FeedAnnotationsResponse, ForkSessionRequest, PendingUserQuestion, PermissionMode,
    PlanDecisionAction, PlanDecisionRequest, PlanDecisionResponse, PlanSessionState,
    RewindSessionRequest, RewindSessionResponse, RolloutPage, SessionDetail, SessionSummary,
    SomaError, SubmitTurnRequest, TodoItem, UsageCallsResponse, ViewMode, WorkspaceCheckpoint,
    WorkspaceCheckpointStore, format_annotations_for_agent,
};

impl SessionBridge {
    /// Creates a new persisted session in [`axon_protocol::SessionMode::ColdStart`].
    pub fn create_session(&self, req: CreateSessionRequest) -> Result<SessionSummary, SomaError> {
        validate_session_id(&req.session_id)?;
        require_non_empty("model_id", &req.model_id)?;
        require_non_empty("provider_id", &req.provider_id)?;

        let session_path = self.session_path(&req.session_id);
        let trace_path = self.trace_path(&req.session_id);
        let mut sessions = self.sessions.write();
        if sessions.contains_key(&req.session_id) || session_path.exists() {
            return Err(SomaError::SessionAlreadyExists(req.session_id));
        }

        let ledger = SessionLedger::create_new(
            &session_path,
            &req.session_id,
            ProtocolVersion::CURRENT,
            &req.model_id,
            &req.provider_id,
            req.timestamp_ms,
        )?;
        let mut trace = JsonlTraceSink::create_new(&trace_path, &req.session_id)?;
        let mut fields = BTreeMap::new();
        fields.insert(
            "model_id".to_string(),
            serde_json::Value::String(req.model_id.clone()),
        );
        fields.insert(
            "provider_id".to_string(),
            serde_json::Value::String(req.provider_id.clone()),
        );
        trace.emit(
            TraceLevel::Info,
            req.timestamp_ms,
            TraceEventKind::Custom {
                name: "session.created".to_string(),
                fields,
            },
        )?;
        let mut budget = BudgetLedger::new(self.config.budget_limits.clone())
            .map_err(|err| SomaError::Budget(err.to_string()))?;
        if let Some(limit) = *self.hard_cost_usd_limit.read() {
            budget
                .set_hard_cost_usd_limit(Some(limit))
                .map_err(|err| SomaError::Budget(err.to_string()))?;
        }
        let shadow = ShadowVault::open(
            &self.config.data_dir,
            &req.session_id,
            DEFAULT_SHADOW_MAX_BYTES,
        )
        .ok();
        let spine_log = JsonlSpineDecisionsLog::open_or_create(
            self.spine_log_path(&req.session_id),
            &req.session_id,
        )?;

        let active = ActiveSession {
            ledger,
            trace,
            budget,
            shadow,
            cut_state: CutRuntimeState::default(),
            spine_log,
            cut_usage: CutUsageTracker::new(),
            view_mode: ViewMode::Studio,
            permission_mode: PermissionMode::SafeAuto,
            model_tier: axon_gateway::ModelTier::Executor,
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            pending_plan_review: None,
            pending_hook_contexts: Vec::new(),
            last_plan_id: None,
            calibrator: PrefixUsageCalibrator::default(),
            last_model_id: req.model_id.clone(),
            compaction_lock: Arc::new(CompactionLock::default()),
            compaction_breaker: CompactionCircuitBreaker::default(),
            staged_annotations: Vec::new(),
            trajectory_events: Vec::new(),
            todos: Vec::new(),
            pending_question: None,
            plan_state: PlanSessionState::Idle,
            session_grants: Vec::new(),
            activated_tools: BTreeSet::new(),
            last_race_report: None,
            consecutive_tool_failures_by_name: BTreeMap::new(),
            initial_workspace_files_snapshot: None,
        };
        let summary = active.summary();
        let model_id = summary.model_id.clone();
        sessions.insert(req.session_id.clone(), active);
        drop(sessions);

        self.emit(BridgeEvent::SessionCreated {
            summary: summary.clone(),
        });
        let _ = self.run_session_hooks(
            &req.session_id,
            crate::HookEventV1::SessionStart,
            None,
            serde_json::json!({
                "event": "session_start",
                "session_id": req.session_id,
                "reason": "created",
                "model_id": model_id,
            }),
        );
        Ok(summary)
    }

    /// Lists both in-memory and disk-persisted sessions.
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, SomaError> {
        let mut map = BTreeMap::new();
        {
            let sessions = self.sessions.read();
            for (id, active) in sessions.iter() {
                map.insert(id.clone(), active.summary());
            }
        }

        for entry in
            fs::read_dir(&self.sessions_dir).map_err(|err| SomaError::Io(err.to_string()))?
        {
            let entry = entry.map_err(|err| SomaError::Io(err.to_string()))?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if map.contains_key(stem) {
                continue;
            }
            let ledger = SessionLedger::open_replay(&path)?;
            let snap = ledger.snapshot();
            let turn_count = ledger
                .records()
                .iter()
                .filter(|rec| matches!(rec.event, RolloutEvent::TurnAppended { .. }))
                .count() as u64;
            map.insert(
                snap.session_id.clone(),
                SessionSummary {
                    session_id: snap.session_id.clone(),
                    model_id: snap.model_id.clone(),
                    provider_id: snap.provider_id.clone(),
                    mode: snap.mode,
                    view_mode: ViewMode::Studio,
                    permission_mode: PermissionMode::SafeAuto,
                    model_tier: axon_gateway::ModelTier::Executor,
                    last_seq: snap.last_seq,
                    turn_count,
                    confirmed_watermark: snap.confirmed_watermark.clone(),
                    attached_clients: Vec::new(),
                },
            );
        }

        Ok(map.into_values().collect())
    }

    /// Loads or replays a session from disk and returns its full detail snapshot.
    pub fn resume_session(&self, session_id: &str) -> Result<SessionDetail, SomaError> {
        validate_session_id(session_id)?;
        let (detail, newly_resumed) = self.ensure_loaded(session_id)?;
        if newly_resumed {
            self.emit(BridgeEvent::SessionResumed {
                summary: detail.summary.clone(),
            });
            let _ = self.run_session_hooks(
                session_id,
                crate::HookEventV1::SessionStart,
                None,
                serde_json::json!({
                    "event": "session_start",
                    "session_id": session_id,
                    "reason": "resumed",
                    "model_id": detail.summary.model_id,
                }),
            );
        }
        Ok(detail)
    }

    /// Attaches a TUI or Desktop client surface to an active session for hot handoff.
    pub fn attach_client(
        &self,
        session_id: &str,
        req: AttachClientRequest,
    ) -> Result<SessionDetail, SomaError> {
        validate_session_id(session_id)?;
        require_non_empty("client_id", &req.client_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;

        let client = AttachedClient {
            client_id: req.client_id,
            surface: req.surface,
            attached_at_ms: req.attached_at_ms,
        };
        let (detail, switched_mode) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active
                .attached_clients
                .insert(client.client_id.clone(), client.clone());
            let switched = if req.switch_view_mode {
                active.view_mode = req.surface;
                Some(req.surface)
            } else {
                None
            };
            (active.detail(), switched)
        };

        self.emit(BridgeEvent::ClientAttached {
            session_id: session_id.to_string(),
            client,
        });
        if let Some(view_mode) = switched_mode {
            self.emit(BridgeEvent::ViewModeSwitched {
                session_id: session_id.to_string(),
                view_mode,
            });
        }
        Ok(detail)
    }

    /// Detaches a client surface from a session.
    ///
    /// When the last attached client detaches, triggers best-effort offline candidate
    /// reflection in memory without promoting anything to long-term memory.
    pub fn detach_client(
        &self,
        session_id: &str,
        client_id: &str,
    ) -> Result<SessionSummary, SomaError> {
        validate_session_id(session_id)?;
        let (summary, all_detached) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.attached_clients.remove(client_id);
            (active.summary(), active.attached_clients.is_empty())
        };
        self.emit(BridgeEvent::ClientDetached {
            session_id: session_id.to_string(),
            client_id: client_id.to_string(),
        });
        if all_detached {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let _ = self.finalize_session_reflection(session_id, now_ms);
        }
        Ok(summary)
    }

    /// Switches the active [`ViewMode`] and broadcasts the change to all connected surfaces.
    pub fn switch_view_mode(
        &self,
        session_id: &str,
        mode: ViewMode,
    ) -> Result<SessionSummary, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;

        let summary = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.view_mode = mode;
            active.summary()
        };
        self.emit(BridgeEvent::ViewModeSwitched {
            session_id: session_id.to_string(),
            view_mode: mode,
        });
        Ok(summary)
    }

    /// Updates the active session's [`PermissionMode`] and broadcasts the change.
    pub fn set_permission_mode(
        &self,
        session_id: &str,
        permission_mode: PermissionMode,
    ) -> Result<SessionSummary, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;

        let summary = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.permission_mode = permission_mode;
            active.summary()
        };
        self.emit(BridgeEvent::PermissionModeSwitched {
            session_id: session_id.to_string(),
            permission_mode,
        });
        Ok(summary)
    }

    /// Returns a bounded chronological window of rollout records for thin-view UI paging.
    pub fn list_records_page(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<RolloutPage, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let clamped_limit = limit.clamp(1, 200);
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        let all = active.ledger.records();
        let total_records = all.len();
        let eligible: Vec<_> = all
            .iter()
            .filter(|rec| before_seq.is_none_or(|b| rec.seq < b))
            .cloned()
            .collect();
        let start = eligible.len().saturating_sub(clamped_limit);
        let has_more = start > 0;
        let records = eligible[start..].to_vec();
        let oldest_seq = records.first().map(|r| r.seq);
        Ok(RolloutPage {
            session_id: session_id.to_string(),
            total_records,
            has_more,
            oldest_seq,
            records,
        })
    }

    /// Exports a deterministic rollout audit summary for a session.
    pub fn export_audit(&self, session_id: &str) -> Result<RolloutAuditExport, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.trace.export_rollout_audit()?)
    }

    /// Returns live cache economics and compaction attribution metrics for a session.
    pub fn cache_economics(&self, session_id: &str) -> Result<CacheEconomicsSummary, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.cut_usage.summary())
    }

    /// Returns per-call token/cost history and aggregated breakdown for `session_id`.
    pub fn usage_calls(&self, session_id: &str) -> Result<UsageCallsResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(UsageCallsResponse {
            session_id: session_id.to_string(),
            calls: active.budget.call_history().to_vec(),
            breakdown: active.budget.usage_breakdown(),
        })
    }

    /// Lists staged line-level diff annotations for a session.
    pub fn list_annotations(&self, session_id: &str) -> Result<Vec<DiffAnnotation>, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.staged_annotations.clone())
    }

    /// Stages a new line-level diff annotation for review feedback.
    pub fn add_annotation(
        &self,
        session_id: &str,
        req: AddDiffAnnotationRequest,
    ) -> Result<DiffAnnotation, SomaError> {
        validate_session_id(session_id)?;
        require_non_empty("file_path", &req.file_path)?;
        require_non_empty("comment", &req.comment)?;
        if req.start_line == 0 {
            return Err(SomaError::InvalidRequest(
                "start_line must be >= 1".to_string(),
            ));
        }
        let end_line = req.end_line.unwrap_or(req.start_line).max(req.start_line);
        let (_, _) = self.ensure_loaded(session_id)?;
        let ann = DiffAnnotation {
            id: format!("ann_{}", &Uuid::new_v4().simple().to_string()[..12]),
            file_path: req.file_path.trim().to_string(),
            start_line: req.start_line,
            end_line,
            comment: req.comment.trim().to_string(),
            side: req.side,
            created_at_ms: req.timestamp_ms,
        };
        let count = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.staged_annotations.push(ann.clone());
            active.staged_annotations.len()
        };
        self.emit(BridgeEvent::DiffAnnotationsUpdated {
            session_id: session_id.to_string(),
            count,
        });
        Ok(ann)
    }

    /// Removes a single staged diff annotation by ID.
    pub fn delete_annotation(&self, session_id: &str, ann_id: &str) -> Result<bool, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let (removed, count) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let before = active.staged_annotations.len();
            active.staged_annotations.retain(|a| a.id != ann_id);
            (
                active.staged_annotations.len() < before,
                active.staged_annotations.len(),
            )
        };
        if removed {
            self.emit(BridgeEvent::DiffAnnotationsUpdated {
                session_id: session_id.to_string(),
                count,
            });
        }
        Ok(removed)
    }

    /// Clears all staged diff annotations for a session.
    pub fn clear_annotations(&self, session_id: &str) -> Result<usize, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let cleared = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let n = active.staged_annotations.len();
            active.staged_annotations.clear();
            n
        };
        self.emit(BridgeEvent::DiffAnnotationsUpdated {
            session_id: session_id.to_string(),
            count: 0,
        });
        Ok(cleared)
    }

    /// Formats staged line-level annotations and feeds them back into the session Agent turn.
    pub async fn feed_annotations(
        &self,
        session_id: &str,
        req: FeedAnnotationsRequest,
    ) -> Result<FeedAnnotationsResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let annotations = self.list_annotations(session_id)?;
        if annotations.is_empty() {
            return Err(SomaError::InvalidRequest(
                "no staged diff annotations to feed back".to_string(),
            ));
        }
        let formatted_prompt =
            format_annotations_for_agent(&annotations, req.instruction.as_deref());
        let turn_outcome = self
            .submit_turn(
                session_id,
                SubmitTurnRequest {
                    content: formatted_prompt.clone(),
                    requested_tool_names: Vec::new(),
                    memory_query: None,
                    dry_run: req.dry_run,
                    stream: req.stream,
                    max_tool_rounds: None,
                    attachment_ids: Vec::new(),
                    timestamp_ms: req.timestamp_ms,
                },
            )
            .await?;
        let cleared = if req.clear_after_feed {
            let _ = self.clear_annotations(session_id)?;
            true
        } else {
            false
        };
        Ok(FeedAnnotationsResponse {
            annotation_count: annotations.len(),
            formatted_prompt,
            cleared,
            turn_outcome,
        })
    }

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
        if new_path.exists() || self.sessions.read().contains_key(&req.new_session_id) {
            return Err(SomaError::SessionAlreadyExists(req.new_session_id));
        }
        let (forked_ledger, view_mode, permission_mode, model_id, activated_tools) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let forked =
                active
                    .ledger
                    .fork_up_to_turn(req.target_turn, &req.new_session_id, new_path)?;
            let model_id = forked.snapshot().model_id.clone();
            (
                forked,
                active.view_mode,
                active.permission_mode,
                model_id,
                active.activated_tools.clone(),
            )
        };
        let trace = JsonlTraceSink::create_new(
            self.traces_dir
                .join(format!("{}.jsonl", req.new_session_id)),
            req.new_session_id.clone(),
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
        let active = ActiveSession {
            ledger: forked_ledger,
            trace,
            budget,
            shadow,
            cut_state: CutRuntimeState::default(),
            spine_log,
            cut_usage: CutUsageTracker::new(),
            view_mode,
            permission_mode,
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
        };
        let summary = active.summary();
        self.sessions.write().insert(req.new_session_id, active);
        self.emit(BridgeEvent::SessionCreated {
            summary: summary.clone(),
        });
        Ok(summary)
    }

    /// Returns the active Plan Review item for `session_id`, if any.
    pub fn get_plan_review(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::PlanReviewItem>, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        Ok(self
            .sessions
            .read()
            .get(session_id)
            .and_then(|active| active.pending_plan_review.clone()))
    }

    /// Creates or replaces a pending Plan Review item and broadcasts `PlanReviewProposed`.
    pub fn create_plan_review(
        &self,
        session_id: &str,
        req: crate::CreatePlanReviewRequest,
    ) -> Result<crate::PlanReviewItem, SomaError> {
        validate_session_id(session_id)?;
        require_non_empty("title", &req.title)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let plan = crate::PlanReviewItem {
            plan_id: format!("plan_{}", Uuid::new_v4().simple()),
            session_id: session_id.to_string(),
            title: req.title.trim().to_string(),
            summary: req.summary.trim().to_string(),
            steps: req
                .steps
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            status: crate::PlanReviewStatus::Pending,
            created_at_ms: req.timestamp_ms,
            feedback: None,
        };
        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.pending_plan_review = Some(plan.clone());
        }
        self.emit(BridgeEvent::PlanReviewProposed {
            session_id: session_id.to_string(),
            plan: plan.clone(),
        });
        Ok(plan)
    }

    /// Approves or rejects the pending Plan Review item, switching out of `PlanOnly` on approve.
    pub fn resolve_plan_review(
        &self,
        session_id: &str,
        req: crate::ResolvePlanReviewRequest,
    ) -> Result<crate::PlanReviewItem, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let (plan, next_mode, switched, synced_plan_state) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let Some(mut plan) = active.pending_plan_review.clone() else {
                return Err(SomaError::SessionNotFound(format!(
                    "no pending plan review for session: {session_id}"
                )));
            };
            plan.status = if req.approve {
                crate::PlanReviewStatus::Approved
            } else {
                crate::PlanReviewStatus::Rejected
            };
            plan.feedback = req.feedback.clone();
            let mut switched = false;
            let mut synced_plan_state = None;
            if req.approve {
                let target_mode = req.switch_to_mode.unwrap_or(PermissionMode::SafeAuto);
                if active.permission_mode != target_mode {
                    active.permission_mode = target_mode;
                    switched = true;
                }
                if let PlanSessionState::AwaitingApproval { plan_id, path, .. } =
                    active.plan_state.clone()
                {
                    let next_state = PlanSessionState::Approved { plan_id, path };
                    active.plan_state = next_state.clone();
                    synced_plan_state = Some(next_state);
                }
            } else if let PlanSessionState::AwaitingApproval {
                target_permission_mode,
                ..
            } = active.plan_state.clone()
            {
                let next_state = if req
                    .feedback
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    PlanSessionState::Drafting {
                        target_permission_mode,
                        revision_feedback: req.feedback.clone(),
                        revision_count: 1,
                    }
                } else {
                    PlanSessionState::Idle
                };
                active.plan_state = next_state.clone();
                synced_plan_state = Some(next_state);
            }
            let next_mode = active.permission_mode;
            active.pending_plan_review = Some(plan.clone());
            (plan, next_mode, switched, synced_plan_state)
        };
        if switched {
            self.emit(BridgeEvent::PermissionModeSwitched {
                session_id: session_id.to_string(),
                permission_mode: next_mode,
            });
        }
        if let Some(plan_state) = synced_plan_state {
            self.emit(BridgeEvent::PlanDecisionApplied {
                session_id: session_id.to_string(),
                plan_id: plan.plan_id.clone(),
                action: if req.approve {
                    PlanDecisionAction::Approve
                } else if matches!(plan_state, PlanSessionState::Drafting { .. }) {
                    PlanDecisionAction::Revise
                } else {
                    PlanDecisionAction::Reject
                },
                plan_state,
            });
        }
        self.emit(BridgeEvent::PlanReviewResolved {
            session_id: session_id.to_string(),
            plan_id: plan.plan_id.clone(),
            approved: req.approve,
            permission_mode: next_mode,
            feedback: req.feedback,
        });
        Ok(plan)
    }

    /// Returns the active multi-model routing tier view for `session_id`.
    pub fn get_model_tier(&self, session_id: &str) -> Result<crate::ModelTierView, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let (tier, session_model) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            (active.model_tier, active.ledger.snapshot().model_id.clone())
        };
        let configured_tiers = self.merged_configured_tiers();
        let effective_model = self.resolve_effective_model_for_tier(tier, &session_model);
        Ok(crate::ModelTierView {
            session_id: session_id.to_string(),
            tier,
            effective_model,
            configured_tiers,
        })
    }

    /// Switches the active [`axon_gateway::ModelTier`] for `session_id`.
    pub fn set_model_tier(
        &self,
        session_id: &str,
        tier: axon_gateway::ModelTier,
    ) -> Result<crate::ModelTierView, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let session_model = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.model_tier = tier;
            active.ledger.snapshot().model_id.clone()
        };
        let configured_tiers = self.merged_configured_tiers();
        let effective_model = self.resolve_effective_model_for_tier(tier, &session_model);
        self.emit(BridgeEvent::ModelTierSwitched {
            session_id: session_id.to_string(),
            tier,
            model_id: effective_model.clone(),
        });
        Ok(crate::ModelTierView {
            session_id: session_id.to_string(),
            tier,
            effective_model,
            configured_tiers,
        })
    }

    fn merged_configured_tiers(&self) -> BTreeMap<String, String> {
        let mut map = self.model_tiers.read().clone();
        if let Some(ref router) = *self.tier_router.read() {
            for (tier, key) in [
                (axon_gateway::ModelTier::Planner, "planner"),
                (axon_gateway::ModelTier::Executor, "executor"),
                (axon_gateway::ModelTier::Fast, "fast"),
                (axon_gateway::ModelTier::Fallback, "fallback"),
            ] {
                if let Some(cfg) = router.tier_config(tier)
                    && let Some(target) = cfg.targets.first()
                {
                    let model = target
                        .model_override
                        .as_deref()
                        .unwrap_or(&target.gateway.default_model);
                    if !model.trim().is_empty() {
                        map.entry(key.to_string())
                            .or_insert_with(|| model.trim().to_string());
                    }
                }
            }
        }
        map
    }

    pub(super) fn resolve_effective_model_for_tier(
        &self,
        tier: axon_gateway::ModelTier,
        fallback_model: &str,
    ) -> String {
        if let Some(ref router) = *self.tier_router.read()
            && let Some(cfg) = router.tier_config(tier)
            && let Some(target) = cfg.targets.first()
        {
            let model = target
                .model_override
                .as_deref()
                .unwrap_or(&target.gateway.default_model);
            if !model.trim().is_empty() {
                return model.trim().to_string();
            }
        }
        let key = match tier {
            axon_gateway::ModelTier::Planner => "planner",
            axon_gateway::ModelTier::Executor => "executor",
            axon_gateway::ModelTier::Fast => "fast",
            axon_gateway::ModelTier::Fallback => "fallback",
        };
        if let Some(mapped) = self.model_tiers.read().get(key)
            && !mapped.trim().is_empty()
        {
            return mapped.trim().to_string();
        }
        if let Some(gw) = self.gateway.read().as_ref()
            && (fallback_model.is_empty()
                || fallback_model == "axon-default"
                || fallback_model == "unconfigured")
        {
            return gw.client.config().default_model.clone();
        }
        fallback_model.to_string()
    }

    /// Probes workspace languages/LSP binaries and returns any ingested or live diagnostics.
    #[must_use]
    pub fn lsp_status(&self) -> crate::LspStatusOverview {
        let ws = self.ops.workspace_root();
        let mut combined = self.lsp_diagnostics.read().clone();
        if !self.lsp.active_pids().is_empty()
            && let Ok(report) = self.lsp.diagnostics(None, 50)
        {
            for d in report.diagnostics {
                let item = crate::LspDiagnosticItem {
                    file: d.path,
                    line: d.line as usize,
                    severity: d.severity,
                    message: d.message,
                    source: d.source,
                };
                if !combined.contains(&item) {
                    combined.push(item);
                }
            }
        }
        crate::lsp::probe_workspace_lsp(&ws, &combined)
    }

    /// Replaces ingested LSP diagnostics for the workspace.
    pub fn set_lsp_diagnostics(&self, diagnostics: Vec<crate::LspDiagnosticItem>) {
        *self.lsp_diagnostics.write() = diagnostics;
    }

    /// Convenience helper wrapping this bridge in an [`Arc`].
    #[must_use]
    pub fn into_shared(self) -> Arc<Self> {
        Arc::new(self)
    }

    pub(super) fn ensure_loaded(
        &self,
        session_id: &str,
    ) -> Result<(SessionDetail, bool), SomaError> {
        {
            let sessions = self.sessions.read();
            if let Some(active) = sessions.get(session_id) {
                return Ok((active.detail(), false));
            }
        }

        let session_path = self.session_path(session_id);
        if !session_path.exists() {
            return Err(SomaError::SessionNotFound(session_id.to_string()));
        }
        let ledger = SessionLedger::open_replay(&session_path)?;
        let trace_path = self.trace_path(session_id);
        let trace = if trace_path.exists() {
            JsonlTraceSink::open_replay(&trace_path)?
        } else {
            JsonlTraceSink::create_new(&trace_path, session_id)?
        };
        let mut budget = BudgetLedger::new(self.config.budget_limits.clone())
            .map_err(|err| SomaError::Budget(err.to_string()))?;
        if let Some(limit) = *self.hard_cost_usd_limit.read() {
            budget
                .set_hard_cost_usd_limit(Some(limit))
                .map_err(|err| SomaError::Budget(err.to_string()))?;
        }
        let mut cut_usage = CutUsageTracker::new();
        let mut replayed_todos: Vec<TodoItem> = Vec::new();
        for rec in ledger.records() {
            match &rec.event {
                RolloutEvent::UsageRecorded { receipt, .. } => {
                    budget
                        .record_receipt(receipt, None)
                        .map_err(|err| SomaError::Budget(err.to_string()))?;
                    cut_usage.observe_receipt(receipt);
                }
                RolloutEvent::ToolResultRecorded { result, .. }
                    if result.tool_name == "todo_write" && result.ok =>
                {
                    if let Some(todos_val) = result.output.get("todos")
                        && let Ok(parsed) =
                            serde_json::from_value::<Vec<TodoItem>>(todos_val.clone())
                    {
                        replayed_todos = parsed;
                    }
                }
                _ => {}
            }
        }
        let shadow =
            ShadowVault::open(&self.config.data_dir, session_id, DEFAULT_SHADOW_MAX_BYTES).ok();
        let spine_log =
            JsonlSpineDecisionsLog::open_or_create(self.spine_log_path(session_id), session_id)?;

        let mut sessions = self.sessions.write();
        if let Some(existing) = sessions.get(session_id) {
            return Ok((existing.detail(), false));
        }
        let active = ActiveSession {
            ledger,
            trace,
            budget,
            shadow,
            cut_state: CutRuntimeState::default(),
            spine_log,
            cut_usage,
            view_mode: ViewMode::Studio,
            permission_mode: PermissionMode::SafeAuto,
            model_tier: axon_gateway::ModelTier::Executor,
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            pending_plan_review: None,
            pending_hook_contexts: Vec::new(),
            last_plan_id: None,
            calibrator: PrefixUsageCalibrator::default(),
            last_model_id: String::new(),
            compaction_lock: Arc::new(CompactionLock::default()),
            compaction_breaker: CompactionCircuitBreaker::default(),
            staged_annotations: Vec::new(),
            trajectory_events: Vec::new(),
            todos: replayed_todos,
            pending_question: None,
            plan_state: PlanSessionState::Idle,
            session_grants: Vec::new(),
            activated_tools: BTreeSet::new(),
            last_race_report: None,
            consecutive_tool_failures_by_name: BTreeMap::new(),
            initial_workspace_files_snapshot: None,
        };
        let detail = active.detail();
        sessions.insert(session_id.to_string(), active);
        Ok((detail, true))
    }

    /// Returns the active structured todo checklist for `session_id`.
    pub fn list_todos(&self, session_id: &str) -> Result<Vec<TodoItem>, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.todos.clone())
    }

    /// Returns any pending `ask_user` clarification prompt awaiting an answer.
    pub fn pending_user_question(
        &self,
        session_id: &str,
    ) -> Result<Option<PendingUserQuestion>, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.pending_question.clone())
    }

    /// Records the user's answer to a pending `ask_user` prompt and optionally continues the turn.
    pub async fn answer_user_question(
        &self,
        session_id: &str,
        req: AnswerUserQuestionRequest,
    ) -> Result<Option<crate::TurnOutcome>, SomaError> {
        validate_session_id(session_id)?;
        require_non_empty("answer", &req.answer)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let question = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let current = active.pending_question.clone().ok_or_else(|| {
                SomaError::InvalidRequest("no pending ask_user question for session".to_string())
            })?;
            if let Some(ref want_id) = req.question_id
                && want_id != &current.question_id
            {
                return Err(SomaError::InvalidRequest(format!(
                    "question_id mismatch: expected '{}', got '{want_id}'",
                    current.question_id
                )));
            }
            active.pending_question = None;
            current
        };

        let answer_text = format!(
            "[ask_user answer to '{}']: {}",
            question.question,
            req.answer.trim()
        );
        if req.continue_turn && self.has_any_model_route() {
            let outcome = self
                .submit_turn(
                    session_id,
                    SubmitTurnRequest {
                        content: answer_text,
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: false,
                        stream: true,
                        max_tool_rounds: None,
                        attachment_ids: Vec::new(),
                        timestamp_ms: req.timestamp_ms,
                    },
                )
                .await?;
            return Ok(Some(outcome));
        }

        let mut sessions = self.sessions.write();
        if let Some(active) = sessions.get_mut(session_id) {
            let turn_index = active.turn_count().max(1);
            let seg = axon_protocol::CanonicalSegment::new(
                format!("user-answer-{}", question.question_id),
                axon_protocol::SegmentKind::UserMessage,
                axon_protocol::TrustTier::User,
                false,
                answer_text,
                Vec::new(),
            );
            active.ledger.append_event(
                req.timestamp_ms,
                RolloutEvent::TurnAppended {
                    turn_index,
                    segments: vec![seg],
                },
            )?;
        }
        Ok(None)
    }

    /// Returns the current `Plan -> Review -> Execute` state for `session_id`.
    pub fn plan_state(&self, session_id: &str) -> Result<PlanSessionState, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.plan_state.clone())
    }

    /// Applies a user decision (`approve`, `revise`, or `reject`) to a session plan.
    pub async fn decide_plan(
        &self,
        session_id: &str,
        req: PlanDecisionRequest,
    ) -> Result<PlanDecisionResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;

        let (plan_id, new_state, new_mode, mode_changed, cont_prompt, synced_review_resolved) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;

            match req.action {
                PlanDecisionAction::Approve => {
                    let (plan_id, path, saved_target) = match &active.plan_state {
                        PlanSessionState::AwaitingApproval {
                            plan_id,
                            path,
                            target_permission_mode,
                            ..
                        } => (plan_id.clone(), path.clone(), *target_permission_mode),
                        _ => {
                            return Err(SomaError::InvalidRequest(
                                "no submitted plan awaiting approval".to_string(),
                            ));
                        }
                    };
                    let target_mode = req
                        .target_permission_mode
                        .or(saved_target)
                        .unwrap_or(PermissionMode::SafeAuto);
                    let mode_changed = active.permission_mode != target_mode;
                    active.permission_mode = target_mode;
                    let next_state = PlanSessionState::Approved {
                        plan_id: plan_id.clone(),
                        path: path.clone(),
                    };
                    active.plan_state = next_state.clone();
                    let synced = if let Some(ref mut item) = active.pending_plan_review {
                        item.status = crate::PlanReviewStatus::Approved;
                        item.feedback = req.feedback.clone();
                        true
                    } else {
                        false
                    };
                    let prompt = format!(
                        "Plan '{plan_id}' ({path}) was approved by the user. Proceed to execute the plan now."
                    );
                    (
                        plan_id,
                        next_state,
                        target_mode,
                        mode_changed,
                        Some(prompt),
                        synced.then_some((true, req.feedback.clone())),
                    )
                }
                PlanDecisionAction::Revise => {
                    let (plan_id, saved_target, prev_revisions) = match &active.plan_state {
                        PlanSessionState::AwaitingApproval {
                            plan_id,
                            target_permission_mode,
                            ..
                        } => (plan_id.clone(), *target_permission_mode, 0u32),
                        PlanSessionState::Drafting {
                            target_permission_mode,
                            revision_count,
                            ..
                        } => (
                            "draft".to_string(),
                            *target_permission_mode,
                            *revision_count,
                        ),
                        _ => {
                            return Err(SomaError::InvalidRequest(
                                "no active plan to revise".to_string(),
                            ));
                        }
                    };
                    let feedback = req
                        .feedback
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let mode_changed = active.permission_mode != PermissionMode::PlanOnly;
                    active.permission_mode = PermissionMode::PlanOnly;
                    let next_state = PlanSessionState::Drafting {
                        target_permission_mode: req.target_permission_mode.or(saved_target),
                        revision_feedback: feedback.clone(),
                        revision_count: prev_revisions.saturating_add(1),
                    };
                    active.plan_state = next_state.clone();
                    let synced = if let Some(ref mut item) = active.pending_plan_review {
                        item.status = crate::PlanReviewStatus::Rejected;
                        item.feedback = feedback.clone();
                        true
                    } else {
                        false
                    };
                    let prompt = match feedback.clone() {
                        Some(fb) => format!(
                            "User requested plan revision with feedback: {fb}\nUpdate the plan and call `submit_plan` again."
                        ),
                        None => "User requested plan revision. Re-evaluate and call `submit_plan` again."
                            .to_string(),
                    };
                    (
                        plan_id,
                        next_state,
                        PermissionMode::PlanOnly,
                        mode_changed,
                        Some(prompt),
                        synced.then_some((false, feedback)),
                    )
                }
                PlanDecisionAction::Reject => {
                    let (plan_id, saved_target) = match &active.plan_state {
                        PlanSessionState::AwaitingApproval {
                            plan_id,
                            target_permission_mode,
                            ..
                        } => (plan_id.clone(), *target_permission_mode),
                        PlanSessionState::Drafting {
                            target_permission_mode,
                            ..
                        } => ("draft".to_string(), *target_permission_mode),
                        PlanSessionState::Approved { plan_id, .. } => (plan_id.clone(), None),
                        PlanSessionState::Idle => {
                            return Err(SomaError::InvalidRequest(
                                "no active plan to reject".to_string(),
                            ));
                        }
                    };
                    let target_mode = req
                        .target_permission_mode
                        .or(saved_target)
                        .unwrap_or(PermissionMode::SafeAuto);
                    let mode_changed = active.permission_mode != target_mode;
                    active.permission_mode = target_mode;
                    active.plan_state = PlanSessionState::Idle;
                    let synced = if let Some(ref mut item) = active.pending_plan_review {
                        item.status = crate::PlanReviewStatus::Rejected;
                        item.feedback = req.feedback.clone();
                        true
                    } else {
                        false
                    };
                    (
                        plan_id,
                        PlanSessionState::Idle,
                        target_mode,
                        mode_changed,
                        None,
                        synced.then_some((false, req.feedback.clone())),
                    )
                }
            }
        };

        if mode_changed {
            self.emit(BridgeEvent::PermissionModeSwitched {
                session_id: session_id.to_string(),
                permission_mode: new_mode,
            });
        }
        if let Some((approved, feedback)) = synced_review_resolved {
            self.emit(BridgeEvent::PlanReviewResolved {
                session_id: session_id.to_string(),
                plan_id: plan_id.clone(),
                approved,
                permission_mode: new_mode,
                feedback,
            });
        }
        self.emit(BridgeEvent::PlanDecisionApplied {
            session_id: session_id.to_string(),
            plan_id,
            action: req.action,
            plan_state: new_state.clone(),
        });

        let continuation = if req.continue_turn
            && let Some(prompt) = cont_prompt
            && self.has_any_model_route()
        {
            Some(
                self.submit_turn(
                    session_id,
                    SubmitTurnRequest {
                        content: prompt,
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: false,
                        stream: true,
                        max_tool_rounds: None,
                        attachment_ids: Vec::new(),
                        timestamp_ms: req.timestamp_ms,
                    },
                )
                .await?,
            )
        } else {
            None
        };

        Ok(PlanDecisionResponse {
            action: req.action,
            plan_state: new_state,
            permission_mode: new_mode,
            continuation,
        })
    }

    pub(super) fn has_any_model_route(&self) -> bool {
        self.gateway.read().is_some() || self.tier_router.read().is_some()
    }

    pub(super) fn session_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir.join(format!("{session_id}.jsonl"))
    }

    pub(super) fn trace_path(&self, session_id: &str) -> PathBuf {
        self.traces_dir.join(format!("{session_id}.jsonl"))
    }

    pub(super) fn spine_log_path(&self, session_id: &str) -> PathBuf {
        self.traces_dir
            .join(format!("{session_id}.spine-decisions.jsonl"))
    }

    pub(super) fn emit(&self, event: BridgeEvent) {
        let _ = self.events.send(event);
    }
}

/// Validates a session identifier against path traversal and empty values.
pub fn validate_session_id(session_id: &str) -> Result<(), SomaError> {
    if session_id.is_empty()
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(SomaError::InvalidRequest(format!(
            "invalid session_id '{session_id}': only ASCII alphanumeric, '-', and '_' are allowed"
        )));
    }
    Ok(())
}

pub(super) fn require_non_empty(label: &str, value: &str) -> Result<(), SomaError> {
    if value.trim().is_empty() {
        return Err(SomaError::InvalidRequest(format!(
            "{label} must not be empty"
        )));
    }
    Ok(())
}
