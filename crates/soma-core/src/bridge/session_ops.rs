use std::collections::BTreeMap;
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
    AddDiffAnnotationRequest, AttachClientRequest, AttachedClient, BridgeEvent,
    CreateSessionRequest, DiffAnnotation, FeedAnnotationsRequest, FeedAnnotationsResponse,
    ForkSessionRequest, PermissionMode, RewindSessionRequest, RewindSessionResponse, RolloutPage,
    SessionDetail, SessionSummary, SomaError, SubmitTurnRequest, UsageCallsResponse, ViewMode,
    WorkspaceCheckpoint, WorkspaceCheckpointStore, format_annotations_for_agent,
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
        let budget = BudgetLedger::new(self.config.budget_limits.clone())
            .map_err(|err| SomaError::Budget(err.to_string()))?;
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
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            last_plan_id: None,
            calibrator: PrefixUsageCalibrator::default(),
            last_model_id: req.model_id.clone(),
            compaction_lock: Arc::new(CompactionLock::default()),
            compaction_breaker: CompactionCircuitBreaker::default(),
            staged_annotations: Vec::new(),
            trajectory_events: Vec::new(),
        };
        let summary = active.summary();
        sessions.insert(req.session_id, active);
        drop(sessions);

        self.emit(BridgeEvent::SessionCreated {
            summary: summary.clone(),
        });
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
        let (forked_ledger, view_mode, permission_mode, model_id) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let forked =
                active
                    .ledger
                    .fork_up_to_turn(req.target_turn, &req.new_session_id, new_path)?;
            let model_id = forked.snapshot().model_id.clone();
            (forked, active.view_mode, active.permission_mode, model_id)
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
        let budget = BudgetLedger::new(self.config.budget_limits.clone())
            .map_err(|err| SomaError::Budget(err.to_string()))?;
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
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            last_plan_id: None,
            calibrator: PrefixUsageCalibrator::new(axon_protocol::ContextWindowBudget::default()),
            last_model_id: model_id,
            compaction_lock: Arc::new(CompactionLock::new()),
            compaction_breaker: CompactionCircuitBreaker::default(),
            staged_annotations: Vec::new(),
            trajectory_events: Vec::new(),
        };
        let summary = active.summary();
        self.sessions.write().insert(req.new_session_id, active);
        self.emit(BridgeEvent::SessionCreated {
            summary: summary.clone(),
        });
        Ok(summary)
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
        let mut cut_usage = CutUsageTracker::new();
        for rec in ledger.records() {
            if let RolloutEvent::UsageRecorded { receipt, .. } = &rec.event {
                budget
                    .record_receipt(receipt, None)
                    .map_err(|err| SomaError::Budget(err.to_string()))?;
                cut_usage.observe_receipt(receipt);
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
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            last_plan_id: None,
            calibrator: PrefixUsageCalibrator::default(),
            last_model_id: String::new(),
            compaction_lock: Arc::new(CompactionLock::default()),
            compaction_breaker: CompactionCircuitBreaker::default(),
            staged_annotations: Vec::new(),
            trajectory_events: Vec::new(),
        };
        let detail = active.detail();
        sessions.insert(session_id.to_string(), active);
        Ok((detail, true))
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
