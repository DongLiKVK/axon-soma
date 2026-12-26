use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use axon_observability::{TraceEventKind, TraceLevel, TraceSink};

use super::super::SessionBridge;
use super::super::session_ops::validate_session_id;
use crate::{
    AxonDispatchParams, AxonEngineClient, AxonEngineHealth, AxonEngineStatus, BridgeEvent,
    SomaError, SwarmProjection,
};

impl SessionBridge {
    /// Returns `true` when an `axon-rs` compute engine endpoint is configured.
    #[must_use]
    pub fn has_engine(&self) -> bool {
        self.engine.is_some()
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

    pub(super) fn require_engine(&self) -> Result<&AxonEngineClient, SomaError> {
        self.engine.as_ref().ok_or_else(|| {
            SomaError::InvalidRequest("axon-rs engine is not configured".to_string())
        })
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
