use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::SomaError;
use crate::engine::{
    AxonApplyBatchRequest, AxonApplyBatchResult, AxonDispatchParams, AxonDispatchReceipt,
    AxonEngineAvailability, AxonEngineConfig, AxonEngineDegradeMode, AxonEngineHealth,
    AxonEngineStatus, AxonMissionAction, AxonMissionRequest, AxonMissionSnapshot,
    AxonPoolRaceHints, AxonRaceOutcome, AxonSteerMode, AxonWaitMode, AxonWaitResult,
    FREE_POOL_COST_TIER, GuardedDispatchOutcome, SubagentBudgetGuard, SubagentDispatchProposal,
    SubagentGateDecision, SwarmProjection, SwarmWorkerState, is_free_pool_tier,
    parse_apply_batch_result, parse_dispatch_receipt, parse_mission_snapshot, parse_wait_result,
    project_swarm_state, swarm_job_id, validate_pool_race_hints, validate_safe_engine_id,
};

/// Pure-Rust HTTP/1.1 + MCP client connecting `soma-core` directly to `axon-rs` (4771).
#[derive(Debug, Clone)]
pub struct AxonEngineClient {
    config: AxonEngineConfig,
    base_url: Url,
}

impl AxonEngineClient {
    /// Fetch a snapshot, retaining pool data if the job listing is unavailable.
    pub async fn swarm_projection(&self) -> Result<SwarmProjection, SomaError> {
        let status = self.status().await?;
        let jobs = self
            .list_jobs()
            .await
            .unwrap_or_else(|_| serde_json::json!([]));
        Ok(project_swarm_state(&status, &jobs, now_unix_ms()))
    }

    /// Fetches a swarm projection, degrading to an offline snapshot if `:4771` is unreachable.
    pub async fn swarm_projection_or_offline(&self) -> SwarmProjection {
        match self.swarm_projection().await {
            Ok(proj) => proj,
            Err(_) => SwarmProjection {
                online: false,
                captured_at_ms: now_unix_ms(),
                effective_writer_concurrency: 0,
                effective_global_concurrency: 0,
                running_jobs: 0,
                queued_jobs: 0,
                free_writer_idle: 0,
                free_readonly_idle: 0,
                needs_human_count: 0,
                stopped_count: 0,
                slots: Vec::new(),
                workers: Vec::new(),
            },
        }
    }

    /// Probes engine readiness and classifies the honest degradation mode.
    pub async fn probe_or_degrade(&self) -> AxonEngineAvailability {
        match self.status().await {
            Ok(status) => {
                if status.ok && status.writer_enabled {
                    AxonEngineAvailability {
                        online: true,
                        mode: AxonEngineDegradeMode::FullWriter,
                        writer_enabled: true,
                        free_readonly_idle: status.free_readonly_idle,
                        free_writer_idle: status.free_writer_idle,
                        degraded_reason: None,
                        status: Some(status),
                    }
                } else if status.ok {
                    AxonEngineAvailability {
                        online: true,
                        mode: AxonEngineDegradeMode::ReadonlyOnly,
                        writer_enabled: false,
                        free_readonly_idle: status.free_readonly_idle,
                        free_writer_idle: status.free_writer_idle,
                        degraded_reason: Some(
                            "axon-rs engine reported writerEnabled=false; degraded to readonly mode"
                                .to_string(),
                        ),
                        status: Some(status),
                    }
                } else {
                    AxonEngineAvailability {
                        online: false,
                        mode: AxonEngineDegradeMode::OfflineSingleAgent,
                        writer_enabled: false,
                        free_readonly_idle: status.free_readonly_idle,
                        free_writer_idle: status.free_writer_idle,
                        degraded_reason: Some(
                            "axon-rs engine reported ok=false; falling back to single agent"
                                .to_string(),
                        ),
                        status: Some(status),
                    }
                }
            }
            Err(err) => AxonEngineAvailability {
                online: false,
                mode: AxonEngineDegradeMode::OfflineSingleAgent,
                writer_enabled: false,
                free_readonly_idle: 0,
                free_writer_idle: 0,
                degraded_reason: Some(format!(
                    "axon-rs engine offline; falling back to single agent: {err}"
                )),
                status: None,
            },
        }
    }

    /// Validates `config` and constructs a loopback engine client.
    pub fn new(config: AxonEngineConfig) -> Result<Self, SomaError> {
        let base_url = config.validate()?;
        Ok(Self { config, base_url })
    }

    /// Returns the validated [`AxonEngineConfig`].
    #[must_use]
    pub fn config(&self) -> &AxonEngineConfig {
        &self.config
    }

    /// Calls `GET /health`.
    pub async fn health(&self) -> Result<AxonEngineHealth, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/health", None).await?;
        decode_json_response(status, &bytes, "axon-rs /health")
    }

    /// Calls `GET /api/status`.
    pub async fn status(&self) -> Result<AxonEngineStatus, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/api/status", None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/status")
    }

    /// Calls `GET /v1/status` (supporting root-level `slotProfiles`, `degradedSlots`, and `readySlots`).
    pub async fn status_v1(&self) -> Result<AxonEngineStatus, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/v1/status", None).await?;
        decode_json_response(status, &bytes, "axon-rs /v1/status")
    }

    /// Calls `GET /api/jobs`.
    pub async fn list_jobs(&self) -> Result<serde_json::Value, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/api/jobs", None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/jobs")
    }

    /// Invokes an MCP tool via `POST /mcp` JSON-RPC 2.0 `tools/call`.
    pub async fn call_mcp_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, SomaError> {
        let rpc_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        let body = serde_json::to_vec(&rpc_req)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        let (status, bytes) = self.http_request(Method::POST, "/mcp", Some(body)).await?;
        let rpc: serde_json::Value = decode_json_response(status, &bytes, "axon-rs /mcp")?;

        if let Some(err) = rpc.get("error") {
            let msg = err
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            return Err(SomaError::Io(format!("axon-rs MCP error: {msg}")));
        }
        let result = rpc
            .get("result")
            .ok_or_else(|| SomaError::Serialization("axon-rs /mcp missing result".to_string()))?;
        if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
            let detail = extract_content_text(result).unwrap_or_else(|| result.to_string());
            return Err(SomaError::InvalidRequest(format!(
                "axon-rs tool '{tool_name}' failed: {detail}"
            )));
        }
        if let Some(structured) = result.get("structuredContent") {
            return Ok(structured.clone());
        }
        if let Some(text) = extract_content_text(result) {
            return serde_json::from_str(&text).or(Ok(serde_json::Value::String(text)));
        }
        Ok(result.clone())
    }

    /// Dispatches a task to `axon-rs` via `axon_dispatch` (defaults to `free_pool`).
    pub async fn dispatch(
        &self,
        params: AxonDispatchParams,
    ) -> Result<serde_json::Value, SomaError> {
        if params.prompt.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "dispatch prompt must not be empty".to_string(),
            ));
        }
        let is_writer = params.role == "writer";
        if is_writer {
            if params.owned_files.is_empty() || params.owned_files.len() > 32 {
                return Err(SomaError::InvalidRequest(
                    "writer dispatch requires 1..=32 owned_files".to_string(),
                ));
            }
            if params.owned_files.iter().any(|path| path.trim().is_empty()) {
                return Err(SomaError::InvalidRequest(
                    "writer dispatch owned_files must not contain blank entries".to_string(),
                ));
            }
        }
        let mut args = serde_json::json!({
            "prompt": params.prompt,
            "role": params.role,
            "maxCostTier": params.max_cost_tier,
            "async": params.async_mode,
        });
        if let Some(ws) = params.workspace_key {
            args["workspaceKey"] = serde_json::Value::String(ws);
        }
        if !params.owned_files.is_empty() {
            args["ownedFiles"] = serde_json::json!(params.owned_files);
        }
        if is_writer {
            args["isolation"] = serde_json::json!("worktree");
            args["keepWorktree"] = serde_json::json!(true);
        } else {
            if let Some(isolation) = params.isolation {
                args["isolation"] = serde_json::Value::String(isolation);
            }
            if let Some(keep_worktree) = params.keep_worktree {
                args["keepWorktree"] = serde_json::Value::Bool(keep_worktree);
            }
        }
        if let Some(race) = params.race {
            args["race"] = serde_json::json!(race);
        }
        if let Some(hedge_after_ms) = params.hedge_after_ms {
            args["hedgeAfterMs"] = serde_json::json!(hedge_after_ms);
        }
        if !params.context_symbols.is_empty() {
            args["contextSymbols"] = serde_json::json!(params.context_symbols);
        }
        if let Some(verify_command) = params.verify_command.filter(|s| !s.trim().is_empty()) {
            args["verifyCommand"] = serde_json::Value::String(verify_command);
        }
        if !params.exclude_slots.is_empty() {
            args["excludeSlots"] = serde_json::json!(params.exclude_slots);
        }
        if let Some(slot_id) = params.slot_id.filter(|s| !s.trim().is_empty()) {
            args["slotId"] = serde_json::Value::String(slot_id);
        }
        self.call_mcp_tool("axon_dispatch", args).await
    }

    /// Dispatches a task with Stage-2 [`AxonPoolRaceHints`], enforcing `free_pool` as a hard rule.
    pub async fn dispatch_with_race_hints(
        &self,
        mut params: AxonDispatchParams,
        hints: AxonPoolRaceHints,
    ) -> Result<AxonDispatchReceipt, SomaError> {
        let tier = if params.max_cost_tier.trim().is_empty() {
            FREE_POOL_COST_TIER.to_string()
        } else {
            params.max_cost_tier.trim().to_string()
        };
        validate_pool_race_hints(&hints, &tier)?;
        params.max_cost_tier = tier;
        params.race = hints.race;
        params.hedge_after_ms = hints.hedge_after_ms;
        if !hints.context_symbols.is_empty() {
            params.context_symbols = hints.context_symbols;
        }
        if hints.verify_command.is_some() {
            params.verify_command = hints.verify_command;
        }
        let raw = self.dispatch(params).await?;
        Ok(parse_dispatch_receipt(raw))
    }

    /// Dispatches a free-pool task under [`SubagentBudgetGuard`], falling back cleanly when braked.
    pub async fn dispatch_guarded(
        &self,
        guard: &mut SubagentBudgetGuard,
        proposal: &SubagentDispatchProposal,
        mut params: AxonDispatchParams,
        hints: Option<AxonPoolRaceHints>,
    ) -> Result<GuardedDispatchOutcome, SomaError> {
        match guard.try_acquire(proposal) {
            SubagentGateDecision::FallbackSingleAgent {
                reason,
                circuit_open,
            } => Ok(GuardedDispatchOutcome::FallbackSingleAgent {
                reason,
                circuit_open,
            }),
            SubagentGateDecision::Allow {
                granted_slots,
                cost_tier,
            } => {
                params.max_cost_tier = cost_tier;
                let res = match hints {
                    Some(pool_hints) => self.dispatch_with_race_hints(params, pool_hints).await,
                    None => self.dispatch(params).await.map(parse_dispatch_receipt),
                };
                match res {
                    Ok(receipt) => Ok(GuardedDispatchOutcome::Dispatched {
                        receipt,
                        granted_slots,
                    }),
                    Err(err) => {
                        guard.record_failure(granted_slots, 0, 0, Some(err.to_string()));
                        Err(err)
                    }
                }
            }
        }
    }

    /// Cancels an active job on `axon-rs` via `POST /api/jobs/{job_id}/cancel`.
    pub async fn cancel_job(
        &self,
        job_id: &str,
        reason: Option<&str>,
    ) -> Result<serde_json::Value, SomaError> {
        let safe_id = validate_safe_engine_id(job_id, "job_id")?;
        let path = format!("/api/jobs/{safe_id}/cancel");
        let payload = serde_json::json!({
            "reason": reason.unwrap_or("cancelled_by_client"),
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        let (status, bytes) = self.http_request(Method::POST, &path, Some(body)).await?;
        decode_json_response(status, &bytes, "axon-rs /api/jobs/{id}/cancel")
    }

    /// Executes a free-pool race or hedged dispatch, waits for the fastest winner, and cancels slow branches.
    pub async fn dispatch_hedged_race(
        &self,
        params: AxonDispatchParams,
        hints: AxonPoolRaceHints,
        wait_timeout_ms: u64,
    ) -> Result<AxonRaceOutcome, SomaError> {
        if wait_timeout_ms == 0 || wait_timeout_ms > 600_000 {
            return Err(SomaError::InvalidRequest(format!(
                "wait_timeout_ms must be in 1..=600000, got {wait_timeout_ms}"
            )));
        }
        let tier = if params.max_cost_tier.trim().is_empty() {
            FREE_POOL_COST_TIER
        } else {
            params.max_cost_tier.trim()
        };
        if !is_free_pool_tier(tier) {
            return Err(SomaError::Budget(format!(
                "hedged race is restricted to '{FREE_POOL_COST_TIER}'; refused tier '{tier}'"
            )));
        }
        validate_pool_race_hints(&hints, tier)?;

        let started = Instant::now();
        let initial_count = hints.race.unwrap_or(1);
        let hedge_delay = hints.hedge_after_ms.unwrap_or(0);
        let mut dispatched_job_ids = Vec::new();
        let mut hedged = false;

        let wait_result = if initial_count == 1 && hedge_delay > 0 {
            let primary = self
                .dispatch_with_race_hints(params.clone(), hints.clone())
                .await?;
            dispatched_job_ids.push(primary.job_id.clone());

            let first_wait_ms = hedge_delay.min(wait_timeout_ms);
            let wait1 = self
                .wait_jobs_typed(&dispatched_job_ids, AxonWaitMode::Any, first_wait_ms)
                .await?;
            if wait1
                .completed
                .iter()
                .any(|w| w.state == SwarmWorkerState::Completed)
            {
                wait1
            } else {
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let remaining = wait_timeout_ms.saturating_sub(elapsed);
                if remaining == 0 {
                    wait1
                } else {
                    let mut hedge_hints = hints;
                    hedge_hints.race = Some(1);
                    let hedge = self.dispatch_with_race_hints(params, hedge_hints).await?;
                    dispatched_job_ids.push(hedge.job_id);
                    hedged = true;
                    let elapsed_after_hedge =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let remaining_after_hedge = wait_timeout_ms.saturating_sub(elapsed_after_hedge);
                    if remaining_after_hedge == 0 {
                        wait1
                    } else {
                        self.wait_jobs_typed(
                            &dispatched_job_ids,
                            AxonWaitMode::Any,
                            remaining_after_hedge,
                        )
                        .await?
                    }
                }
            }
        } else {
            for _ in 0..initial_count {
                let receipt = self
                    .dispatch_with_race_hints(params.clone(), hints.clone())
                    .await?;
                dispatched_job_ids.push(receipt.job_id);
            }
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let remaining = wait_timeout_ms.saturating_sub(elapsed).max(1);
            self.wait_jobs_typed(&dispatched_job_ids, AxonWaitMode::Any, remaining)
                .await?
        };

        let Some(winner) = wait_result
            .completed
            .iter()
            .find(|w| w.state == SwarmWorkerState::Completed)
        else {
            return Err(SomaError::Io(format!(
                "hedged race finished with no completed winner (dispatched={dispatched_job_ids:?}, failed={:?}, timed_out={})",
                wait_result.failed_job_ids, wait_result.timed_out
            )));
        };
        let winner_job_id = winner.job_id.clone();
        let winner_result = find_raw_job_entry(&wait_result.raw, &winner_job_id)
            .unwrap_or_else(|| wait_result.raw.clone());
        let winner_status = "completed".to_string();

        let mut cancelled_job_ids = Vec::new();
        let mut failed_cancel_job_ids = Vec::new();
        for job_id in &dispatched_job_ids {
            if job_id == &winner_job_id {
                continue;
            }
            match self.cancel_job(job_id, Some("race_loser_cancelled")).await {
                Ok(_) => cancelled_job_ids.push(job_id.clone()),
                Err(_) => failed_cancel_job_ids.push(job_id.clone()),
            }
        }

        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(AxonRaceOutcome {
            winner_job_id,
            winner_status,
            winner_result,
            dispatched_job_ids,
            cancelled_job_ids,
            failed_cancel_job_ids,
            hedged,
            elapsed_ms,
        })
    }

    /// Queries a single job receipt via `axon_job_status`.
    pub async fn job_status(&self, job_id: &str) -> Result<serde_json::Value, SomaError> {
        if job_id.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "job_id must not be empty".to_string(),
            ));
        }
        self.call_mcp_tool("axon_job_status", serde_json::json!({ "jobId": job_id }))
            .await
    }

    /// Waits for tracked jobs via `axon_wait` (`mode`: `"any"` or `"all"`).
    pub async fn wait_jobs(
        &self,
        job_ids: &[String],
        mode: &str,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, SomaError> {
        if job_ids.is_empty() || job_ids.len() > 32 {
            return Err(SomaError::InvalidRequest(
                "wait_jobs requires 1..=32 job_ids".to_string(),
            ));
        }
        if job_ids.iter().any(|id| id.trim().is_empty()) {
            return Err(SomaError::InvalidRequest(
                "wait_jobs job_ids must not contain blank entries".to_string(),
            ));
        }
        let normalized_mode = mode.trim();
        if normalized_mode != "any" && normalized_mode != "all" {
            return Err(SomaError::InvalidRequest(format!(
                "wait_jobs mode must be 'any' or 'all', got '{normalized_mode}'"
            )));
        }
        if timeout_ms > 600_000 {
            return Err(SomaError::InvalidRequest(format!(
                "wait_jobs timeout_ms must be <= 600000, got {timeout_ms}"
            )));
        }
        self.call_mcp_tool(
            "axon_wait",
            serde_json::json!({
                "jobIds": job_ids,
                "mode": normalized_mode,
                "timeoutMs": timeout_ms,
            }),
        )
        .await
    }

    /// Waits for tracked jobs via `axon_wait` and parses a strongly typed [`AxonWaitResult`].
    pub async fn wait_jobs_typed(
        &self,
        job_ids: &[String],
        mode: AxonWaitMode,
        timeout_ms: u64,
    ) -> Result<AxonWaitResult, SomaError> {
        let raw = self.wait_jobs(job_ids, mode.as_str(), timeout_ms).await?;
        Ok(parse_wait_result(raw, mode))
    }

    /// Applies disjoint isolated writer worktrees via `axon_apply_batch`, degrading gracefully
    /// to [`AxonApplyBatchResult::readonly_degraded`] when `:4771` is offline or read-only.
    pub async fn apply_batch(
        &self,
        req: &AxonApplyBatchRequest,
    ) -> Result<AxonApplyBatchResult, SomaError> {
        req.validate()?;
        let items: Vec<Value> = req
            .items
            .iter()
            .map(|item| {
                let mut obj = serde_json::json!({
                    "worktreePath": item.worktree_path,
                    "ownedFiles": item.owned_files,
                });
                if let Some(job_id) = &item.job_id {
                    obj["jobId"] = Value::String(job_id.clone());
                }
                obj
            })
            .collect();
        let mut args = serde_json::json!({
            "workspaceKey": req.workspace_key,
            "items": items,
            "cleanupWorktrees": req.cleanup_worktrees,
        });
        if let Some(cmd) = &req.verify_command {
            args["verifyCommand"] = Value::String(cmd.clone());
        }
        if let Some(cmd) = &req.post_merge_verify_command {
            args["postMergeVerifyCommand"] = Value::String(cmd.clone());
        }
        if let Some(head) = &req.expected_repo_head {
            args["expectedRepoHead"] = Value::String(head.clone());
        }
        if let Some(ms) = req.verify_timeout_ms {
            args["verifyTimeoutMs"] = Value::from(ms);
        }

        match self.call_mcp_tool("axon_apply_batch", args).await {
            Ok(val) => Ok(parse_apply_batch_result(val, req)),
            Err(SomaError::Io(msg)) => Ok(AxonApplyBatchResult::readonly_degraded(
                req,
                format!("axon-rs engine unavailable; degraded to readonly mode: {msg}"),
            )),
            Err(SomaError::InvalidRequest(msg)) if is_readonly_error_message(&msg) => {
                Ok(AxonApplyBatchResult::readonly_degraded(req, msg))
            }
            Err(err) => Err(err),
        }
    }

    /// Submits an end-to-end mission via `axon_mission`.
    pub async fn dispatch_mission(
        &self,
        goal: &str,
        workspace_key: &str,
        max_cost_tier: &str,
    ) -> Result<serde_json::Value, SomaError> {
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
    pub async fn mission(&self, req: &AxonMissionRequest) -> Result<serde_json::Value, SomaError> {
        req.validate()?;
        let body =
            serde_json::to_vec(req).map_err(|err| SomaError::Serialization(err.to_string()))?;
        let (status, bytes) = self
            .http_request(Method::POST, "/api/mission", Some(body))
            .await?;
        decode_json_response(status, &bytes, "axon-rs /api/mission")
    }

    /// Watches a Stage-2 mission snapshot via `GET /api/mission/{mission_id}`.
    pub async fn mission_watch(&self, mission_id: &str) -> Result<serde_json::Value, SomaError> {
        let trimmed = validate_safe_engine_id(mission_id, "mission_id")?;
        let path = format!("/api/mission/{trimmed}");
        let (status, bytes) = self.http_request(Method::GET, &path, None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/mission/{id}")
    }

    async fn http_request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Bytes), SomaError> {
        let host = self
            .base_url
            .host_str()
            .ok_or_else(|| SomaError::InvalidRequest("missing engine host".to_string()))?
            .to_string();
        let port = self.base_url.port_or_known_default().unwrap_or(4771);
        let connect_host = host.trim_matches(['[', ']']).to_string();
        let host_header = format!("{host}:{port}");
        let deadline = Duration::from_millis(self.config.timeout_ms);

        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, host_header);
        if json_body.is_some() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(tok) = self.config.mcp_token.as_deref() {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                let value = HeaderValue::from_str(&format!("Bearer {trimmed}")).map_err(|_| {
                    SomaError::InvalidRequest(
                        "invalid engine auth header (token redacted)".to_string(),
                    )
                })?;
                builder = builder.header(AUTHORIZATION, value);
            }
        }
        let payload = json_body.map(Bytes::from).unwrap_or_default();
        let request = builder
            .body(Full::new(payload))
            .map_err(|err| SomaError::Io(format!("failed to build engine request: {err}")))?;

        timeout(deadline, async move {
            let tcp = TcpStream::connect((connect_host.as_str(), port))
                .await
                .map_err(|err| {
                    SomaError::Io(format!(
                        "failed connecting to axon-rs engine at {connect_host}:{port}: {err}"
                    ))
                })?;
            let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
                .await
                .map_err(|err| SomaError::Io(format!("engine HTTP/1.1 handshake failed: {err}")))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(request)
                .await
                .map_err(|err| SomaError::Io(format!("engine HTTP/1.1 request failed: {err}")))?;
            let status = resp.status();
            let body = resp
                .into_body()
                .collect()
                .await
                .map_err(|err| SomaError::Io(format!("failed reading engine response: {err}")))?
                .to_bytes();
            Ok((status, body))
        })
        .await
        .map_err(|_| {
            SomaError::Io(format!(
                "axon-rs engine request timed out after {}ms",
                self.config.timeout_ms
            ))
        })?
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_readonly_error_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "writer_disabled",
        "writerenabled",
        "readonly",
        "read-only",
        "read_only",
        "permission",
        "policy blocked",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn find_raw_job_entry(raw: &Value, job_id: &str) -> Option<Value> {
    for key in ["completed", "jobs", "done"] {
        if let Some(arr) = raw[key].as_array() {
            for item in arr {
                if swarm_job_id(item) == Some(job_id) {
                    return Some(item.clone());
                }
            }
        }
    }
    None
}

fn decode_json_response<T: serde::de::DeserializeOwned>(
    status: StatusCode,
    bytes: &[u8],
    label: &str,
) -> Result<T, SomaError> {
    if !status.is_success() {
        let body = String::from_utf8_lossy(bytes);
        return Err(SomaError::Io(format!(
            "{label} returned HTTP {}: {body}",
            status.as_u16()
        )));
    }
    serde_json::from_slice(bytes)
        .map_err(|err| SomaError::Serialization(format!("failed decoding {label} response: {err}")))
}

fn extract_content_text(result: &serde_json::Value) -> Option<String> {
    result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}
