use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use axon_observability::{TraceEventKind, TraceLevel, TraceSink};

use super::super::SessionBridge;
use super::super::session_ops::validate_session_id;
use crate::{
    AxonDispatchParams, AxonEngineClient, AxonEngineHealth, AxonEngineStatus, AxonMissionSnapshot,
    AxonMissionState, BridgeEvent, SomaError, SwarmProjection, parse_mission_snapshot,
};

const MAX_TRACKED_MISSIONS: usize = 64;

impl SessionBridge {
    /// Returns `true` when an `axon-rs` compute engine endpoint is configured.
    #[must_use]
    pub fn has_engine(&self) -> bool {
        self.engine.is_some()
    }

    /// Returns whether subagent delegation strictly requires an active Axon `:4771` engine.
    #[must_use]
    pub fn require_axon_engine_for_subagents(&self) -> bool {
        self.require_axon_engine_for_subagents
            .load(Ordering::SeqCst)
    }

    /// Enables or disables strict Axon-only routing for delegated subagents (no local fallback).
    pub fn set_require_axon_engine_for_subagents(&self, required: bool) {
        self.require_axon_engine_for_subagents
            .store(required, Ordering::SeqCst);
    }

    /// Queries real-time Swarm projection from `127.0.0.1:4771` and broadcasts updates.
    pub async fn swarm_projection(&self) -> Result<SwarmProjection, SomaError> {
        let projection = self.require_engine()?.swarm_projection().await?;
        self.emit(BridgeEvent::SwarmProjected {
            session_id: "*".to_string(),
            projection: projection.clone(),
        });
        Ok(projection)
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
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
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

    /// Lists tracked Axon missions observed in this bridge process.
    #[must_use]
    pub fn list_tracked_missions(&self) -> Vec<AxonMissionSnapshot> {
        self.tracked_missions.read().values().cloned().collect()
    }

    /// Invokes MCP `axon_mission` on `:4771`, tracks the resulting snapshot, and emits trace/events.
    pub async fn engine_mission(
        &self,
        session_id: &str,
        arguments: serde_json::Value,
    ) -> Result<AxonMissionSnapshot, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let action = arguments
            .get("action")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("run")
            .to_string();
        let raw = self.require_engine()?.mission_mcp(arguments).await?;
        let snap = parse_mission_snapshot(raw);
        self.record_mission_snapshot(session_id, "engine.mission", &action, &snap)?;
        Ok(snap)
    }

    /// Watches an Axon mission via MCP `axon_mission_watch`, updating tracked state and events.
    pub async fn engine_mission_watch(
        &self,
        session_id: &str,
        mission_id: &str,
        timeout_ms: u64,
    ) -> Result<AxonMissionSnapshot, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let raw = self
            .require_engine()?
            .mission_watch_mcp(mission_id, Some(session_id), timeout_ms)
            .await?;
        let mut snap = parse_mission_snapshot(raw);
        if snap.mission_id.is_empty() {
            snap.mission_id = mission_id.to_string();
        }
        self.record_mission_snapshot(session_id, "engine.mission_watch", "watch", &snap)?;
        Ok(snap)
    }

    pub(super) fn record_mission_snapshot(
        &self,
        session_id: &str,
        trace_name: &str,
        action: &str,
        snap: &AxonMissionSnapshot,
    ) -> Result<(), SomaError> {
        if !snap.mission_id.is_empty() {
            let mut map = self.tracked_missions.write();
            if !map.contains_key(&snap.mission_id)
                && map.len() >= MAX_TRACKED_MISSIONS
                && let Some(oldest) = map.keys().next().cloned()
            {
                map.remove(&oldest);
            }
            map.insert(snap.mission_id.clone(), snap.clone());
        }
        let state_str = format_mission_state(snap.state);
        let needs_action = super::mission_tool::snapshot_needs_action(snap);
        let mut fields = BTreeMap::new();
        fields.insert(
            "mission_id".to_string(),
            serde_json::Value::String(snap.mission_id.clone()),
        );
        fields.insert(
            "action".to_string(),
            serde_json::Value::String(action.to_string()),
        );
        fields.insert(
            "state".to_string(),
            serde_json::Value::String(state_str.to_string()),
        );
        fields.insert(
            "needs_action".to_string(),
            serde_json::Value::Bool(needs_action),
        );
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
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
                    name: trace_name.to_string(),
                    fields,
                },
            )?;
        }
        self.emit(BridgeEvent::EngineMissionUpdated {
            session_id: session_id.to_string(),
            mission_id: snap.mission_id.clone(),
            action: action.to_string(),
            state: state_str.to_string(),
            phase: snap.phase.clone(),
            needs_action,
        });
        Ok(())
    }

    pub(super) fn require_engine(&self) -> Result<&AxonEngineClient, SomaError> {
        self.engine.as_ref().ok_or_else(|| {
            SomaError::InvalidRequest("axon-rs engine is not configured".to_string())
        })
    }
}

fn format_mission_state(state: AxonMissionState) -> &'static str {
    match state {
        AxonMissionState::Queued => "queued",
        AxonMissionState::Running => "running",
        AxonMissionState::Paused => "paused",
        AxonMissionState::NeedsAction => "needs_action",
        AxonMissionState::Completed => "completed",
        AxonMissionState::Cancelled => "cancelled",
        AxonMissionState::Failed => "failed",
        AxonMissionState::Unknown => "unknown",
    }
}

pub(super) async fn fetch_engine_status_with_v1_fallback(
    engine: &AxonEngineClient,
) -> Result<AxonEngineStatus, SomaError> {
    match engine.status_v1().await {
        Ok(st) => Ok(st),
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("HTTP 404") || msg.contains("HTTP 405") {
                engine.status().await
            } else {
                Err(err)
            }
        }
    }
}
