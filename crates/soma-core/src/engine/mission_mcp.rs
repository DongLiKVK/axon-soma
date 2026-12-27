use serde_json::Value;

use crate::SomaError;
use crate::engine::{
    AxonEngineClient, AxonMissionAction, AxonMissionRequest, AxonMissionSnapshot,
    AxonPoolRaceHints, AxonSteerMode, FREE_POOL_COST_TIER, parse_mission_snapshot,
    validate_pool_race_hints, validate_safe_engine_id,
};

/// Maximum long-poll timeout accepted by `axon_mission_watch` on `axon-rs :4771`.
pub const MAX_MISSION_WATCH_TIMEOUT_MS: u64 = 120_000;

/// Default long-poll timeout for `axon_mission_watch`.
pub const DEFAULT_MISSION_WATCH_TIMEOUT_MS: u64 = 30_000;

impl AxonEngineClient {
    /// Submits an end-to-end mission via `axon_mission`.
    pub async fn dispatch_mission(
        &self,
        goal: &str,
        workspace_key: &str,
        max_cost_tier: &str,
    ) -> Result<Value, SomaError> {
        self.call_mcp_tool(
            "axon_mission",
            serde_json::json!({
                "goal": goal,
                "workspaceKey": workspace_key,
                "maxCostTier": max_cost_tier,
            }),
        )
        .await
    }

    /// Invokes MCP `axon_mission` on `:4771` with pre-validated camelCase arguments.
    pub async fn mission_mcp(&self, arguments: Value) -> Result<Value, SomaError> {
        self.call_mcp_tool("axon_mission", arguments).await
    }

    /// Invokes MCP `axon_mission_watch` with Condvar-friendly long-poll timeout.
    pub async fn mission_watch_mcp(
        &self,
        mission_id: &str,
        session_id: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Value, SomaError> {
        let trimmed = validate_safe_engine_id(mission_id, "mission_id")?;
        let clamped_ms = timeout_ms.min(MAX_MISSION_WATCH_TIMEOUT_MS);
        let mut args = serde_json::json!({
            "missionId": trimmed,
            "timeoutMs": clamped_ms,
        });
        if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
            args["sessionId"] = Value::String(sid.to_string());
        }
        let http_timeout_ms = self
            .config()
            .timeout_ms
            .max(clamped_ms.saturating_add(5_000));
        self.call_mcp_tool_with_timeout("axon_mission_watch", args, http_timeout_ms)
            .await
    }

    /// Submits a typed Stage-2 mission (`POST /api/mission`, `action: "run"`).
    pub async fn submit_mission(
        &self,
        goal: &str,
        workspace_key: Option<&str>,
        max_cost_tier: Option<&str>,
        pool_hints: Option<AxonPoolRaceHints>,
    ) -> Result<AxonMissionSnapshot, SomaError> {
        let tier = max_cost_tier
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(FREE_POOL_COST_TIER);
        if let Some(hints) = &pool_hints {
            let race_or_hedge =
                hints.race.is_some_and(|r| r > 1) || hints.hedge_after_ms.is_some_and(|ms| ms > 0);
            if race_or_hedge {
                validate_pool_race_hints(hints, tier)?;
            } else {
                validate_pool_race_hints(hints, FREE_POOL_COST_TIER)?;
            }
        }
        let req = AxonMissionRequest {
            action: AxonMissionAction::Run,
            mission_id: None,
            goal: Some(goal.to_string()),
            instruction: None,
            steer_mode: None,
            workspace_key: workspace_key.map(str::to_string),
            max_cost_tier: Some(tier.to_string()),
            pool_hints,
        };
        let raw = self.mission(&req).await?;
        Ok(parse_mission_snapshot(raw))
    }

    /// Fetches the current snapshot of a Stage-2 mission (`GET /api/mission/{mission_id}`).
    pub async fn mission_status(&self, mission_id: &str) -> Result<AxonMissionSnapshot, SomaError> {
        let raw = self.mission_watch(mission_id).await?;
        Ok(parse_mission_snapshot(raw))
    }

    /// Steers an active Stage-2 mission (`POST /api/mission`, `action: "steer"`).
    pub async fn steer_mission(
        &self,
        mission_id: &str,
        instruction: &str,
        steer_mode: AxonSteerMode,
    ) -> Result<AxonMissionSnapshot, SomaError> {
        let req = AxonMissionRequest {
            action: AxonMissionAction::Steer,
            mission_id: Some(mission_id.to_string()),
            goal: None,
            instruction: Some(instruction.to_string()),
            steer_mode: Some(steer_mode),
            workspace_key: None,
            max_cost_tier: None,
            pool_hints: None,
        };
        let raw = self.mission(&req).await?;
        Ok(parse_mission_snapshot(raw))
    }

    /// Cancels an active Stage-2 mission (`POST /api/mission`, `action: "cancel"`).
    pub async fn cancel_mission(
        &self,
        mission_id: &str,
        reason: Option<&str>,
    ) -> Result<AxonMissionSnapshot, SomaError> {
        let req = AxonMissionRequest {
            action: AxonMissionAction::Cancel,
            mission_id: Some(mission_id.to_string()),
            goal: None,
            instruction: reason.map(str::to_string),
            steer_mode: None,
            workspace_key: None,
            max_cost_tier: None,
            pool_hints: None,
        };
        let raw = self.mission(&req).await?;
        Ok(parse_mission_snapshot(raw))
    }

    /// Sends a strongly typed Stage-2 mission control request to `POST /api/mission`.
    pub async fn mission(&self, req: &AxonMissionRequest) -> Result<Value, SomaError> {
        req.validate()?;
        let body =
            serde_json::to_vec(req).map_err(|err| SomaError::Serialization(err.to_string()))?;
        let (status, bytes) = self
            .http_request(http::Method::POST, "/api/mission", Some(body))
            .await?;
        super::client::decode_json_response(status, &bytes, "axon-rs /api/mission")
    }

    /// Watches a Stage-2 mission snapshot via `GET /api/mission/{mission_id}`.
    pub async fn mission_watch(&self, mission_id: &str) -> Result<Value, SomaError> {
        let trimmed = validate_safe_engine_id(mission_id, "mission_id")?;
        let path = format!("/api/mission/{trimmed}");
        let (status, bytes) = self.http_request(http::Method::GET, &path, None).await?;
        super::client::decode_json_response(status, &bytes, "axon-rs /api/mission/{id}")
    }
}
