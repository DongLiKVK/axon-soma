use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axon_budget::{BudgetLedger, BudgetLimits};
use axon_client_context::{ContextAssemblyRequest, ContextOrchestrator, FileAttachmentStore};
use axon_gateway::{GatewayClient, GatewayConfig, ProviderAuth};
use axon_memory::{
    JsonlMemoryStore, MemoryEntry, MemoryProvenance, MemoryQuery, MemoryRecallHit, MemoryStore,
};
use axon_observability::{
    JsonlTraceSink, RolloutAuditExport, TraceEventKind, TraceLevel, TraceSink,
};
use axon_ops_adapter::{ExecutorPolicy, ToolDirectory};
use axon_protocol::{
    AttributedFragment, CanonicalSegment, ConfirmedWatermark, ExecDecision, GatewayRequest,
    ProtocolVersion, SegmentKind, ToolCallRequest, ToolCallResult, TrustTier, UsageProvenance,
};
use axon_session::{RolloutEvent, SessionLedger};
use parking_lot::RwLock;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::{
    AttachClientRequest, AttachedClient, AxonDispatchParams, AxonEngineClient, AxonEngineConfig,
    AxonEngineHealth, AxonEngineStatus, BridgeEvent, ConfigureGatewayRequest, CreateSessionRequest,
    GatewayApiFormat, GatewayStatusView, InvokeToolRequest, InvokeToolResponse, LocalWorkspaceOps,
    PendingToolApproval, ResolveApprovalRequest, RolloutPage, SessionDetail, SessionSummary,
    SomaError, SubmitTurnRequest, ToolsOverview, TurnOutcome, ViewMode, WorkspaceConfigView,
    WriteMemoryRequest,
};

const BROADCAST_CAPACITY: usize = 128;

/// Configuration for opening a [`SessionBridge`].
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub data_dir: PathBuf,
    pub workspace_root: Option<PathBuf>,
    pub gateway: Option<GatewayConfig>,
    pub engine: Option<AxonEngineConfig>,
    pub budget_limits: BudgetLimits,
}

#[derive(Debug)]
struct ActiveSession {
    ledger: SessionLedger,
    trace: JsonlTraceSink,
    budget: BudgetLedger,
    view_mode: ViewMode,
    attached_clients: BTreeMap<String, AttachedClient>,
    pending_approvals: BTreeMap<String, PendingToolApproval>,
    last_plan_id: Option<Uuid>,
}

impl ActiveSession {
    fn turn_count(&self) -> u64 {
        self.ledger
            .records()
            .iter()
            .filter(|rec| matches!(rec.event, RolloutEvent::TurnAppended { .. }))
            .count() as u64
    }

    fn summary(&self) -> SessionSummary {
        let snap = self.ledger.snapshot();
        SessionSummary {
            session_id: snap.session_id.clone(),
            model_id: snap.model_id.clone(),
            provider_id: snap.provider_id.clone(),
            mode: snap.mode,
            view_mode: self.view_mode,
            last_seq: snap.last_seq,
            turn_count: self.turn_count(),
            confirmed_watermark: snap.confirmed_watermark.clone(),
            attached_clients: self.attached_clients.values().cloned().collect(),
        }
    }

    fn detail(&self) -> SessionDetail {
        let real_billed_receipts = self.budget.real_billed().receipt_count;
        let simulated_receipts = self
            .budget
            .bucket(UsageProvenance::SimulatedMockServer)
            .receipt_count;
        SessionDetail {
            summary: self.summary(),
            records: self.ledger.records().to_vec(),
            real_billed_receipts,
            simulated_receipts,
        }
    }

    fn history_fragments(&self) -> Vec<AttributedFragment> {
        let mut out = Vec::new();
        for rec in self.ledger.records() {
            if let RolloutEvent::TurnAppended { segments, .. } = &rec.event {
                for seg in segments {
                    out.push(AttributedFragment {
                        id: seg.segment_id.clone(),
                        kind: seg.kind,
                        trust_tier: seg.trust_tier,
                        source: format!("rollout:seq-{}", rec.seq),
                        content: seg.content.clone(),
                        token_estimate: None,
                    });
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
struct RuntimeGateway {
    client: GatewayClient,
    api_format: GatewayApiFormat,
}

impl RuntimeGateway {
    fn status_view(&self) -> GatewayStatusView {
        let cfg = self.client.config();
        GatewayStatusView {
            configured: true,
            provider_id: Some(cfg.provider_id.clone()),
            endpoint_url: Some(cfg.endpoint_url.clone()),
            default_model: Some(cfg.default_model.clone()),
            api_format: Some(self.api_format),
            has_auth: !matches!(cfg.auth, ProviderAuth::None),
            expected_provenance: Some(cfg.expected_provenance),
        }
    }
}

/// Shared local owner of session ledgers, memory, attachments, traces, and hot-handoff events.
#[derive(Debug)]
pub struct SessionBridge {
    config: BridgeConfig,
    sessions_dir: PathBuf,
    traces_dir: PathBuf,
    sessions: RwLock<BTreeMap<String, ActiveSession>>,
    memory: RwLock<JsonlMemoryStore>,
    attachments: FileAttachmentStore,
    ops: LocalWorkspaceOps,
    orchestrator: ContextOrchestrator,
    gateway: RwLock<Option<RuntimeGateway>>,
    engine: Option<AxonEngineClient>,
    events: broadcast::Sender<BridgeEvent>,
}

impl SessionBridge {
    /// Initializes persistent bridge directories and opens backing stores.
    pub fn open(config: BridgeConfig) -> Result<Self, SomaError> {
        let sessions_dir = config.data_dir.join("sessions");
        let memory_dir = config.data_dir.join("memory");
        let attachments_dir = config.data_dir.join("attachments");
        let traces_dir = config.data_dir.join("traces");

        for dir in [&sessions_dir, &memory_dir, &attachments_dir, &traces_dir] {
            fs::create_dir_all(dir).map_err(|err| SomaError::Io(err.to_string()))?;
        }

        // Validate budget limits eagerly.
        let _ = BudgetLedger::new(config.budget_limits.clone())
            .map_err(|err| SomaError::Budget(err.to_string()))?;

        let memory = JsonlMemoryStore::open_or_create(memory_dir.join("entries.jsonl"))?;
        let attachments = FileAttachmentStore::open_or_create(&attachments_dir)
            .map_err(|err| SomaError::Context(err.to_string()))?;
        let workspace_root = config
            .workspace_root
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| config.data_dir.clone());
        let ops = LocalWorkspaceOps::new(workspace_root)?;
        let gateway = match &config.gateway {
            Some(gw_cfg) => Some(RuntimeGateway {
                client: GatewayClient::new(gw_cfg.clone())?,
                api_format: GatewayApiFormat::AxonProtocol,
            }),
            None => None,
        };
        let engine = match &config.engine {
            Some(eng_cfg) => Some(AxonEngineClient::new(eng_cfg.clone())?),
            None => None,
        };
        let (events, _) = broadcast::channel(BROADCAST_CAPACITY);

        Ok(Self {
            config,
            sessions_dir,
            traces_dir,
            sessions: RwLock::new(BTreeMap::new()),
            memory: RwLock::new(memory),
            attachments,
            ops,
            orchestrator: ContextOrchestrator::default(),
            gateway: RwLock::new(gateway),
            engine,
            events,
        })
    }

    /// Returns the redacted status of the active in-memory LLM gateway.
    #[must_use]
    pub fn gateway_status(&self) -> GatewayStatusView {
        self.gateway.read().as_ref().map_or(
            GatewayStatusView {
                configured: false,
                provider_id: None,
                endpoint_url: None,
                default_model: None,
                api_format: None,
                has_auth: false,
                expected_provenance: None,
            },
            RuntimeGateway::status_view,
        )
    }

    /// Configures or clears the in-memory runtime LLM gateway without persisting credentials.
    pub fn configure_gateway(
        &self,
        req: ConfigureGatewayRequest,
    ) -> Result<GatewayStatusView, SomaError> {
        if req.clear {
            *self.gateway.write() = None;
            return Ok(self.gateway_status());
        }

        let provider_id = req
            .provider_id
            .ok_or_else(|| SomaError::InvalidRequest("provider_id is required".to_string()))?;
        let endpoint_url = req
            .endpoint_url
            .ok_or_else(|| SomaError::InvalidRequest("endpoint_url is required".to_string()))?;
        let default_model = req
            .default_model
            .ok_or_else(|| SomaError::InvalidRequest("default_model is required".to_string()))?;
        let auth = match req.api_key {
            Some(ref key) if !key.trim().is_empty() => ProviderAuth::Bearer(key.trim().to_string()),
            _ => ProviderAuth::None,
        };
        let cfg = GatewayConfig {
            provider_id,
            endpoint_url,
            default_model,
            auth,
            timeout_ms: req.timeout_ms.unwrap_or(60_000),
            expected_provenance: req
                .expected_provenance
                .unwrap_or(UsageProvenance::RealProviderReceipt),
        };
        let client = GatewayClient::new(cfg)?;
        let runtime = RuntimeGateway {
            client,
            api_format: req.api_format,
        };
        let view = runtime.status_view();
        *self.gateway.write() = Some(runtime);
        Ok(view)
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

    /// Returns `true` when an `axon-rs` compute engine endpoint is configured.
    #[must_use]
    pub fn has_engine(&self) -> bool {
        self.engine.is_some()
    }

    /// Subscribes to real-time [`BridgeEvent`] updates across all sessions.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<BridgeEvent> {
        self.events.subscribe()
    }

    /// Returns the number of currently loaded sessions.
    #[must_use]
    pub fn active_session_count(&self) -> usize {
        self.sessions.read().len()
    }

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

        let active = ActiveSession {
            ledger,
            trace,
            budget,
            view_mode: ViewMode::Studio,
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            last_plan_id: None,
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
    pub fn detach_client(
        &self,
        session_id: &str,
        client_id: &str,
    ) -> Result<SessionSummary, SomaError> {
        validate_session_id(session_id)?;
        let summary = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.attached_clients.remove(client_id);
            active.summary()
        };
        self.emit(BridgeEvent::ClientDetached {
            session_id: session_id.to_string(),
            client_id: client_id.to_string(),
        });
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

    /// Runs L3 context assembly and optionally executes a live gateway call without holding locks across `.await`.
    pub async fn submit_turn(
        &self,
        session_id: &str,
        req: SubmitTurnRequest,
    ) -> Result<TurnOutcome, SomaError> {
        validate_session_id(session_id)?;
        require_non_empty("content", &req.content)?;
        let active_gateway = if req.dry_run {
            None
        } else {
            let guard = self.gateway.read().clone();
            if guard.is_none() {
                return Err(SomaError::InvalidRequest(
                    "gateway is not configured; pass dry_run=true or configure /v1/gateway"
                        .to_string(),
                ));
            }
            guard
        };

        let (_, _) = self.ensure_loaded(session_id)?;
        let (turn_index, assembly, gw_req_model) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let snap = active.ledger.snapshot().clone();
            let turn_index = active.turn_count() + 1;
            let model_for_gw = active_gateway
                .as_ref()
                .map(|gw| {
                    if snap.model_id == "axon-default" || snap.model_id == "unconfigured" {
                        gw.client.config().default_model.clone()
                    } else {
                        snap.model_id.clone()
                    }
                })
                .unwrap_or_else(|| snap.model_id.clone());
            let mut fragments = active.history_fragments();
            fragments.push(AttributedFragment {
                id: format!("user-t{turn_index}"),
                kind: SegmentKind::UserMessage,
                trust_tier: TrustTier::User,
                source: "user".to_string(),
                content: req.content.clone(),
                token_estimate: None,
            });
            let requested_tools = if !req.dry_run
                && req.requested_tool_names.is_empty()
                && active_gateway
                    .as_ref()
                    .is_some_and(|gw| gw.api_format == GatewayApiFormat::OpenaiCompat)
            {
                self.ops.all_schemas().into_iter().map(|s| s.name).collect()
            } else {
                req.requested_tool_names.clone()
            };
            let assemble_req = ContextAssemblyRequest {
                session_id: snap.session_id.clone(),
                session_mode: snap.mode,
                model_id: model_for_gw.clone(),
                provider_id: snap.provider_id.clone(),
                turn_index,
                fragments,
                attachments: Vec::new(),
                requested_tool_names: requested_tools,
                result_handles: Vec::new(),
                memory_query: req.memory_query.clone(),
                confirmed_watermark: snap.confirmed_watermark.clone(),
                capabilities: None,
                previous_plan_id: active.last_plan_id,
            };
            let memory_guard = self.memory.read();
            let outcome = self
                .orchestrator
                .assemble(
                    &assemble_req,
                    &self.attachments,
                    &self.ops,
                    Some(&*memory_guard),
                    Some(&active.budget),
                )
                .map_err(|err| SomaError::Context(err.to_string()))?;
            drop(memory_guard);

            let mut all_segments = outcome.plan.stable_prefix_segments.clone();
            all_segments.extend(outcome.plan.dynamic_suffix_segments.clone());
            active.ledger.append_event(
                req.timestamp_ms,
                RolloutEvent::TurnAppended {
                    turn_index,
                    segments: all_segments,
                },
            )?;
            active.last_plan_id = Some(outcome.plan.plan_id);
            (turn_index, outcome, model_for_gw)
        };

        self.emit(BridgeEvent::PromptPlanned {
            session_id: session_id.to_string(),
            turn_index,
            plan_id: assembly.plan.plan_id,
            prefix_sha256: assembly.plan.prefix_sha256.clone(),
            prefix_bytes: assembly.plan.prefix_bytes,
            compacted: assembly.compaction_report.folded_segment_count > 0,
            folded_segments: assembly.compaction_report.folded_segment_count,
        });

        let compacted = assembly.compaction_report.folded_segment_count > 0;
        if req.dry_run {
            return Ok(TurnOutcome {
                turn_index,
                plan: assembly.plan,
                output_text: None,
                usage: None,
                confirmed_watermark: None,
                compacted,
                recalled_memory_ids: assembly.recalled_memory_ids,
            });
        }

        let gw = active_gateway
            .ok_or_else(|| SomaError::InvalidRequest("gateway not configured".to_string()))?;
        let gw_req = GatewayRequest {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            model: gw_req_model,
            plan: assembly.plan.clone(),
            stream: req.stream || gw.api_format == GatewayApiFormat::OpenaiCompat,
            max_output_tokens: None,
            temperature: None,
        };

        let delta_tx = self.events.clone();
        let delta_session = session_id.to_string();
        let gw_res = match gw.api_format {
            GatewayApiFormat::OpenaiCompat => {
                gw.client
                    .send_openai_chat_stream(&gw_req, |chunk| {
                        let _ = delta_tx.send(BridgeEvent::TurnDelta {
                            session_id: delta_session.clone(),
                            turn_index,
                            delta: chunk.to_string(),
                        });
                    })
                    .await
            }
            GatewayApiFormat::AxonProtocol if req.stream => {
                gw.client
                    .send_stream_with_callback(&gw_req, |chunk| {
                        let _ = delta_tx.send(BridgeEvent::TurnDelta {
                            session_id: delta_session.clone(),
                            turn_index,
                            delta: chunk.to_string(),
                        });
                    })
                    .await
            }
            GatewayApiFormat::AxonProtocol => gw.client.send_request(&gw_req).await,
        };

        let resp = match gw_res {
            Ok(resp) => resp,
            Err(err) => {
                self.emit(BridgeEvent::TurnFailed {
                    session_id: session_id.to_string(),
                    turn_index,
                    error: err.to_string(),
                });
                return Err(SomaError::Gateway(err));
            }
        };

        let watermark = ConfirmedWatermark {
            turn_index,
            prefix_sha256: assembly.plan.prefix_sha256.clone(),
            confirmed_segment_count: assembly.plan.stable_prefix_segments.len(),
        };

        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active
                .budget
                .record_receipt(&resp.usage, None)
                .map_err(|err| SomaError::Budget(err.to_string()))?;
            active.trace.emit(
                TraceLevel::Info,
                req.timestamp_ms,
                TraceEventKind::UsageObserved {
                    provider_id: gw.client.config().provider_id.clone(),
                    model_id: resp.model.clone(),
                    request_id: resp.request_id,
                    receipt: resp.usage.clone(),
                },
            )?;
            if !resp.output_text.trim().is_empty() {
                let assistant_seg = CanonicalSegment::new(
                    format!("assistant-t{turn_index}"),
                    SegmentKind::AssistantMessage,
                    TrustTier::Agent,
                    false,
                    resp.output_text.clone(),
                    Vec::new(),
                );
                active.ledger.append_event(
                    req.timestamp_ms,
                    RolloutEvent::TurnAppended {
                        turn_index,
                        segments: vec![assistant_seg],
                    },
                )?;
            }
            active.ledger.append_event(
                req.timestamp_ms,
                RolloutEvent::UsageRecorded {
                    turn_index,
                    receipt: resp.usage.clone(),
                },
            )?;
            active.ledger.append_event(
                req.timestamp_ms,
                RolloutEvent::WatermarkConfirmed {
                    watermark: watermark.clone(),
                },
            )?;
        }

        self.emit(BridgeEvent::TurnCompleted {
            session_id: session_id.to_string(),
            turn_index,
            output_text: resp.output_text.clone(),
            usage: resp.usage.clone(),
            confirmed_watermark: watermark.clone(),
        });

        for call in resp.tool_calls {
            let _ = self.process_tool_call(session_id, turn_index, call, req.timestamp_ms);
        }

        Ok(TurnOutcome {
            turn_index,
            plan: assembly.plan,
            output_text: Some(resp.output_text),
            usage: Some(resp.usage),
            confirmed_watermark: Some(watermark),
            compacted,
            recalled_memory_ids: assembly.recalled_memory_ids,
        })
    }

    /// Writes a durable memory entry into the shared JSONL store.
    pub fn write_memory(&self, req: WriteMemoryRequest) -> Result<MemoryEntry, SomaError> {
        let provenance = MemoryProvenance {
            source: req.source,
            session_id: req.session_id,
            recorded_at_ms: req.recorded_at_ms,
            trust_tier: req.trust_tier,
            verified: req.verified,
            tags: req.tags,
        };
        let entry = MemoryEntry::new(req.entry_id, req.topic, req.scope, req.content, provenance)?;
        self.memory
            .write()
            .write_entry(entry.clone(), req.recorded_at_ms)?;
        Ok(entry)
    }

    /// Recalls matching memory entries strictly as `SegmentKind::MemoryRecall`.
    pub fn recall_memory(&self, query: &MemoryQuery) -> Result<Vec<MemoryRecallHit>, SomaError> {
        Ok(self.memory.read().recall(query)?)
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

    /// Returns the built-in tool directory and active sandboxed workspace root.
    pub fn tools_overview(&self) -> Result<ToolsOverview, SomaError> {
        let tools = self
            .ops
            .list_directory()
            .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
        Ok(ToolsOverview {
            workspace_root: self.ops.workspace_root().display().to_string(),
            tools,
        })
    }

    /// Returns the active sandboxed workspace root.
    #[must_use]
    pub fn workspace_view(&self) -> WorkspaceConfigView {
        WorkspaceConfigView {
            workspace_root: self.ops.workspace_root().display().to_string(),
        }
    }

    /// Updates the sandboxed workspace root directory.
    pub fn set_workspace_root(&self, path: PathBuf) -> Result<WorkspaceConfigView, SomaError> {
        let canonical = self.ops.set_workspace_root(path)?;
        Ok(WorkspaceConfigView {
            workspace_root: canonical.display().to_string(),
        })
    }

    /// Lists pending user approval items for a session.
    pub fn list_approvals(&self, session_id: &str) -> Result<Vec<PendingToolApproval>, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let sessions = self.sessions.read();
        let active = sessions
            .get(session_id)
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
        Ok(active.pending_approvals.values().cloned().collect())
    }

    /// Invokes a built-in workspace tool through the policy gate (queuing mutating calls for approval).
    pub fn invoke_tool(
        &self,
        session_id: &str,
        req: InvokeToolRequest,
    ) -> Result<InvokeToolResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let access_mode = self.ops.lookup_access_mode(&req.tool_name)?;
        let call = ToolCallRequest {
            call_id: format!("call_{}", Uuid::new_v4().simple()),
            tool_name: req.tool_name,
            arguments: req.arguments,
            access_mode,
            timeout_ms: None,
        };
        let turn_index = {
            let sessions = self.sessions.read();
            sessions
                .get(session_id)
                .map_or(1, ActiveSession::turn_count)
        };
        self.process_tool_call(session_id, turn_index, call, req.timestamp_ms)
    }

    /// Approves or rejects a pending mutating tool call by `approval_id`.
    pub fn resolve_approval(
        &self,
        session_id: &str,
        approval_id: &str,
        req: ResolveApprovalRequest,
    ) -> Result<InvokeToolResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let (approval, turn_index) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let found = active
                .pending_approvals
                .remove(approval_id)
                .ok_or_else(|| {
                    SomaError::SessionNotFound(format!("approval not found: {approval_id}"))
                })?;
            let turn_idx = active.turn_count();
            (found, turn_idx)
        };

        self.emit(BridgeEvent::ApprovalResolved {
            session_id: session_id.to_string(),
            approval_id: approval_id.to_string(),
            approved: req.approve,
            reason: req.reason.clone(),
        });

        if !req.approve {
            let reject_msg = req.reason.unwrap_or_else(|| "rejected by user".to_string());
            let result = ToolCallResult {
                call_id: approval.call.call_id.clone(),
                tool_name: approval.call.tool_name.clone(),
                ok: false,
                output: serde_json::json!({ "rejected": true }),
                error: Some(reject_msg.clone()),
                duration_ms: Some(0),
            };
            {
                let mut sessions = self.sessions.write();
                let active = sessions
                    .get_mut(session_id)
                    .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
                active.ledger.append_event(
                    req.timestamp_ms,
                    RolloutEvent::ToolResultRecorded {
                        turn_index,
                        result: result.clone(),
                    },
                )?;
            }
            self.emit(BridgeEvent::ToolCallFinished {
                session_id: session_id.to_string(),
                call_id: approval.call.call_id,
                tool_name: approval.call.tool_name,
                ok: false,
                output_preview: reject_msg,
                offloaded_handle: None,
                unified_diff: None,
            });
            return Ok(InvokeToolResponse {
                status: "rejected".to_string(),
                result: Some(result),
                offloaded_handle: None,
                unified_diff: None,
                approval: None,
            });
        }

        self.execute_and_record_tool(session_id, turn_index, &approval.call, req.timestamp_ms)
    }

    fn process_tool_call(
        &self,
        session_id: &str,
        turn_index: u64,
        mut call: ToolCallRequest,
        timestamp_ms: u64,
    ) -> Result<InvokeToolResponse, SomaError> {
        call.access_mode = self.ops.lookup_access_mode(&call.tool_name)?;
        let decision = self.ops.evaluate(&call);
        let args_preview = serde_json::to_string(&call.arguments).unwrap_or_default();
        let args_preview_short = args_preview.chars().take(180).collect::<String>();

        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.trace.emit(
                TraceLevel::Info,
                timestamp_ms,
                TraceEventKind::PolicyEvaluated {
                    tool_name: call.tool_name.clone(),
                    decision: decision.clone(),
                },
            )?;
            active.ledger.append_event(
                timestamp_ms,
                RolloutEvent::ToolCallRecorded {
                    turn_index,
                    request: call.clone(),
                },
            )?;
        }

        self.emit(BridgeEvent::ToolCallProposed {
            session_id: session_id.to_string(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            access_mode: call.access_mode,
            arguments_preview: args_preview_short,
        });

        match decision {
            ExecDecision::Deny { reason } => Err(SomaError::InvalidRequest(reason)),
            ExecDecision::PromptUser { reason, summary } => {
                let unified_diff = self.ops.preview_call(&call)?;
                let approval = PendingToolApproval {
                    approval_id: format!("appr_{}", Uuid::new_v4().simple()),
                    session_id: session_id.to_string(),
                    call,
                    reason,
                    summary,
                    unified_diff: unified_diff.clone(),
                    created_at_ms: timestamp_ms,
                };
                {
                    let mut sessions = self.sessions.write();
                    let active = sessions
                        .get_mut(session_id)
                        .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
                    active
                        .pending_approvals
                        .insert(approval.approval_id.clone(), approval.clone());
                }
                self.emit(BridgeEvent::ApprovalRequested {
                    session_id: session_id.to_string(),
                    approval: approval.clone(),
                });
                Ok(InvokeToolResponse {
                    status: "approval_required".to_string(),
                    result: None,
                    offloaded_handle: None,
                    unified_diff,
                    approval: Some(approval),
                })
            }
            ExecDecision::Allow { .. } => {
                self.execute_and_record_tool(session_id, turn_index, &call, timestamp_ms)
            }
        }
    }

    fn execute_and_record_tool(
        &self,
        session_id: &str,
        turn_index: u64,
        call: &ToolCallRequest,
        timestamp_ms: u64,
    ) -> Result<InvokeToolResponse, SomaError> {
        let exec = self.ops.execute_single_approved(call, 4_096)?;
        let result = ToolCallResult {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            ok: exec.ok,
            output: serde_json::json!({
                "preview": exec.output_preview,
                "offloaded_handle": exec.offloaded_handle,
            }),
            error: exec.error.clone(),
            duration_ms: Some(exec.duration_ms),
        };
        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.ledger.append_event(
                timestamp_ms,
                RolloutEvent::ToolResultRecorded {
                    turn_index,
                    result: result.clone(),
                },
            )?;
        }
        let preview_or_err = if exec.ok {
            exec.output_preview
        } else {
            exec.error.unwrap_or(exec.output_preview)
        };
        self.emit(BridgeEvent::ToolCallFinished {
            session_id: session_id.to_string(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            ok: exec.ok,
            output_preview: preview_or_err,
            offloaded_handle: exec.offloaded_handle.clone(),
            unified_diff: exec.unified_diff.clone(),
        });
        Ok(InvokeToolResponse {
            status: "executed".to_string(),
            result: Some(result),
            offloaded_handle: exec.offloaded_handle,
            unified_diff: exec.unified_diff,
            approval: None,
        })
    }

    /// Queries `GET /health` on the connected `axon-rs` compute engine.
    pub async fn engine_health(&self) -> Result<AxonEngineHealth, SomaError> {
        self.require_engine()?.health().await
    }

    /// Queries `GET /api/status` on the connected `axon-rs` compute engine.
    pub async fn engine_status(&self) -> Result<AxonEngineStatus, SomaError> {
        self.require_engine()?.status().await
    }

    /// Queries `GET /api/jobs` on the connected `axon-rs` compute engine.
    pub async fn engine_jobs(&self) -> Result<serde_json::Value, SomaError> {
        self.require_engine()?.list_jobs().await
    }

    /// Queries `axon_job_status` over `/mcp` on the connected `axon-rs` compute engine.
    pub async fn engine_job_status(&self, job_id: &str) -> Result<serde_json::Value, SomaError> {
        self.require_engine()?.job_status(job_id).await
    }

    /// Dispatches work to `axon-rs` via MCP `axon_dispatch`, records a trace event, and broadcasts live progress.
    pub async fn dispatch_to_engine(
        &self,
        session_id: &str,
        params: AxonDispatchParams,
    ) -> Result<serde_json::Value, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let role = params.role.clone();
        let max_cost_tier = params.max_cost_tier.clone();
        let result = self.require_engine()?.dispatch(params).await?;

        let job_id = result
            .get("jobId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let mut fields = BTreeMap::new();
        fields.insert(
            "job_id".to_string(),
            serde_json::Value::String(job_id.clone()),
        );
        fields.insert("role".to_string(), serde_json::Value::String(role.clone()));
        fields.insert(
            "max_cost_tier".to_string(),
            serde_json::Value::String(max_cost_tier.clone()),
        );
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.trace.emit(
                TraceLevel::Info,
                ts_ms,
                TraceEventKind::Custom {
                    name: "engine.dispatched".to_string(),
                    fields,
                },
            )?;
        }
        self.emit(BridgeEvent::EngineDispatched {
            session_id: session_id.to_string(),
            job_id,
            role,
            max_cost_tier,
        });
        Ok(result)
    }

    fn require_engine(&self) -> Result<&AxonEngineClient, SomaError> {
        self.engine.as_ref().ok_or_else(|| {
            SomaError::InvalidRequest("axon-rs engine is not configured".to_string())
        })
    }

    /// Convenience helper wrapping this bridge in an [`Arc`].
    #[must_use]
    pub fn into_shared(self) -> Arc<Self> {
        Arc::new(self)
    }

    fn ensure_loaded(&self, session_id: &str) -> Result<(SessionDetail, bool), SomaError> {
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
        for rec in ledger.records() {
            if let RolloutEvent::UsageRecorded { receipt, .. } = &rec.event {
                budget
                    .record_receipt(receipt, None)
                    .map_err(|err| SomaError::Budget(err.to_string()))?;
            }
        }

        let mut sessions = self.sessions.write();
        if let Some(existing) = sessions.get(session_id) {
            return Ok((existing.detail(), false));
        }
        let active = ActiveSession {
            ledger,
            trace,
            budget,
            view_mode: ViewMode::Studio,
            attached_clients: BTreeMap::new(),
            pending_approvals: BTreeMap::new(),
            last_plan_id: None,
        };
        let detail = active.detail();
        sessions.insert(session_id.to_string(), active);
        Ok((detail, true))
    }

    fn session_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir.join(format!("{session_id}.jsonl"))
    }

    fn trace_path(&self, session_id: &str) -> PathBuf {
        self.traces_dir.join(format!("{session_id}.jsonl"))
    }

    fn emit(&self, event: BridgeEvent) {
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

fn require_non_empty(label: &str, value: &str) -> Result<(), SomaError> {
    if value.trim().is_empty() {
        return Err(SomaError::InvalidRequest(format!(
            "{label} must not be empty"
        )));
    }
    Ok(())
}
