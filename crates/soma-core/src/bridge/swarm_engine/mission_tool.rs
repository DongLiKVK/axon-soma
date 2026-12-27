use std::path::Path;

use serde_json::{Value, json};

use super::super::{MAX_SUBAGENT_DEPTH, SessionBridge};
use crate::{
    AxonMissionSnapshot, AxonMissionState, DEFAULT_MISSION_WATCH_TIMEOUT_MS, FREE_POOL_COST_TIER,
    MAX_MISSION_WATCH_TIMEOUT_MS, SomaError, ToolExecutionOutput, is_free_pool_tier,
    validate_safe_engine_id,
};

pub(in crate::bridge) const ASYNC_SUBAGENT_TOOL_NAMES: &[&str] = &[
    "delegate_subagent",
    "subagent_status",
    "wait_subagent",
    "review_subagent_diff",
    "axon_mission",
    "axon_mission_watch",
];

pub(in crate::bridge) fn is_async_subagent_tool_name(name: &str) -> bool {
    ASYNC_SUBAGENT_TOOL_NAMES.contains(&name)
}

const VALID_ACTIONS: &[&str] = &[
    "run", "steer", "pause", "resume", "rework", "undo", "cancel",
];
const VALID_APPROVALS: &[&str] = &["once", "today", "deny"];
const VALID_STEER_MODES: &[&str] = &["amend", "restart"];
const MAX_FOCUS_FILES: usize = 32;

pub(super) fn tool_err(message: impl Into<String>) -> ToolExecutionOutput {
    ToolExecutionOutput {
        ok: false,
        output_preview: String::new(),
        offloaded_handle: None,
        unified_diff: None,
        error: Some(message.into()),
        duration_ms: 0,
        sandbox_probe: None,
    }
}

fn non_empty_str<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn state_label(state: AxonMissionState) -> &'static str {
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

pub(super) fn snapshot_needs_action(snap: &AxonMissionSnapshot) -> bool {
    if snap.state == AxonMissionState::NeedsAction || snap.needs_action_reason.is_some() {
        return true;
    }
    let root = snap.raw.get("mission").unwrap_or(&snap.raw);
    for obj in [root, &snap.raw] {
        match obj.get("needsAction").or_else(|| obj.get("needs_action")) {
            Some(Value::Bool(true)) => return true,
            Some(Value::Object(map)) if !map.is_empty() => return true,
            _ => {}
        }
        if obj
            .get("clarificationQuestion")
            .or_else(|| obj.get("clarification_question"))
            .or_else(|| obj.get("pendingApproval"))
            .or_else(|| obj.get("pending_approval"))
            .is_some_and(|v| !v.is_null())
        {
            return true;
        }
    }
    false
}

fn snapshot_summary_output(action: &str, snap: &AxonMissionSnapshot) -> ToolExecutionOutput {
    let needs_action = snapshot_needs_action(snap);
    let is_terminal = matches!(
        snap.state,
        AxonMissionState::Completed | AxonMissionState::Failed | AxonMissionState::Cancelled
    );
    let root = snap.raw.get("mission").unwrap_or(&snap.raw);
    let subtask_count = root
        .get("subtaskCount")
        .or_else(|| root.get("subtask_count"))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .or_else(|| {
            root.get("subtasks")
                .or_else(|| root.get("tasks"))
                .and_then(Value::as_array)
                .map(Vec::len)
        })
        .unwrap_or(snap.job_ids.len());
    let summary = root
        .get("summary")
        .and_then(Value::as_str)
        .or_else(|| snap.raw.get("summary").and_then(Value::as_str))
        .map(str::to_string);
    let next_step = if needs_action {
        "mission requires user clarification or approval; relay needs_action_reason to the user and resume/steer via axon_mission"
    } else if is_terminal {
        "mission reached terminal state"
    } else {
        "call axon_mission_watch with this mission_id to wait for needs_action or completion"
    };
    let payload = json!({
        "ok": snap.ok,
        "mission_id": snap.mission_id,
        "action": action,
        "state": state_label(snap.state),
        "phase": snap.phase,
        "needs_action": needs_action,
        "needs_action_reason": snap.needs_action_reason,
        "is_terminal": is_terminal,
        "subtask_count": subtask_count,
        "job_ids": snap.job_ids,
        "summary": summary,
        "error": snap.error,
        "next_step": next_step,
    });
    ToolExecutionOutput {
        ok: snap.ok,
        output_preview: serde_json::to_string_pretty(&payload)
            .unwrap_or_else(|_| payload.to_string()),
        offloaded_handle: None,
        unified_diff: None,
        error: snap.error.clone(),
        duration_ms: 0,
        sandbox_probe: None,
    }
}

/// Validates tool/HTTP arguments and produces camelCase MCP arguments for `axon_mission`.
pub(crate) fn build_axon_mission_mcp_args(
    session_id: &str,
    default_workspace: &str,
    args: &Value,
) -> Result<(String, Value), String> {
    let action = non_empty_str(args, &["action"]).unwrap_or("run");
    if !VALID_ACTIONS.contains(&action) {
        return Err(format!(
            "invalid axon_mission action '{action}'; expected one of: {}",
            VALID_ACTIONS.join(", ")
        ));
    }
    let max_cost_tier =
        non_empty_str(args, &["max_cost_tier", "maxCostTier"]).unwrap_or(FREE_POOL_COST_TIER);
    if !is_free_pool_tier(max_cost_tier) {
        return Err(
            "paid cost tiers are blocked by default; only 'free_pool' is permitted".to_string(),
        );
    }
    let mut mcp = json!({
        "sessionId": session_id,
        "action": action,
        "maxCostTier": max_cost_tier,
    });

    if action == "run" {
        let Some(prompt) = non_empty_str(args, &["prompt", "goal"]) else {
            return Err("axon_mission action 'run' requires non-empty 'prompt'".to_string());
        };
        mcp["prompt"] = Value::String(prompt.to_string());
    } else {
        let mission_id = non_empty_str(args, &["mission_id", "missionId"]).unwrap_or("");
        let valid_id =
            validate_safe_engine_id(mission_id, "mission_id").map_err(|e| e.to_string())?;
        mcp["missionId"] = Value::String(valid_id.to_string());
        if action == "steer" {
            let Some(prompt) = non_empty_str(args, &["prompt", "instruction"]) else {
                return Err("axon_mission action 'steer' requires non-empty 'prompt'".to_string());
            };
            mcp["prompt"] = Value::String(prompt.to_string());
        } else if let Some(prompt) = non_empty_str(args, &["prompt", "instruction"]) {
            mcp["prompt"] = Value::String(prompt.to_string());
        }
    }

    if let Some(raw_ws) = non_empty_str(args, &["workspace_key", "workspaceKey"]) {
        if raw_ws.contains('\0') || !Path::new(raw_ws).is_absolute() {
            return Err("workspace_key must be a valid absolute path".to_string());
        }
        mcp["workspaceKey"] = Value::String(raw_ws.to_string());
    } else if !default_workspace.trim().is_empty() {
        mcp["workspaceKey"] = Value::String(default_workspace.to_string());
    }

    if let Some(items) = args
        .get("focus_files")
        .or_else(|| args.get("focusFiles"))
        .and_then(Value::as_array)
    {
        if items.len() > MAX_FOCUS_FILES {
            return Err(format!(
                "focus_files must contain at most {MAX_FOCUS_FILES} entries"
            ));
        }
        let mut clean = Vec::with_capacity(items.len());
        for item in items {
            let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err("focus_files entries must be non-empty strings".to_string());
            };
            clean.push(s.to_string());
        }
        if !clean.is_empty() {
            mcp["focusFiles"] = json!(clean);
        }
    }

    if let Some(cmd) = non_empty_str(args, &["verify_command", "verifyCommand"]) {
        mcp["verifyCommand"] = Value::String(cmd.to_string());
    }
    if let Some(reply) = non_empty_str(args, &["clarification_reply", "clarificationReply"]) {
        mcp["clarificationReply"] = Value::String(reply.to_string());
    }
    if let Some(approval) = non_empty_str(args, &["approval"]) {
        if !VALID_APPROVALS.contains(&approval) {
            return Err(format!(
                "invalid approval '{approval}'; expected one of: {}",
                VALID_APPROVALS.join(", ")
            ));
        }
        mcp["approval"] = Value::String(approval.to_string());
    }
    if let Some(steer_mode) = non_empty_str(args, &["steer_mode", "steerMode"]) {
        if !VALID_STEER_MODES.contains(&steer_mode) {
            return Err(format!(
                "invalid steer_mode '{steer_mode}'; expected one of: {}",
                VALID_STEER_MODES.join(", ")
            ));
        }
        mcp["steerMode"] = Value::String(steer_mode.to_string());
    }

    Ok((action.to_string(), mcp))
}

impl SessionBridge {
    pub(super) async fn exec_axon_mission(
        &self,
        session_id: &str,
        args: &Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        if self.subagent_depth >= MAX_SUBAGENT_DEPTH {
            return Ok(tool_err(format!(
                "recursive axon_mission invocation forbidden (max_depth={MAX_SUBAGENT_DEPTH})"
            )));
        }
        if self.require_engine().is_err() {
            return Ok(tool_err(
                "axon_mission requires an active Axon compute engine (:4771); local fallback is disabled. Start/connect Axon :4771 and retry.",
            ));
        }
        let ws = self.ops.workspace_root().display().to_string();
        let (action, mcp_args) = match build_axon_mission_mcp_args(session_id, &ws, args) {
            Ok(pair) => pair,
            Err(msg) => return Ok(tool_err(msg)),
        };
        match self.engine_mission(session_id, mcp_args).await {
            Ok(snap) => Ok(snapshot_summary_output(&action, &snap)),
            Err(err) => Ok(tool_err(format!(
                "axon_mission failed on Axon compute engine (:4771); local fallback is disabled: {err}"
            ))),
        }
    }

    pub(super) async fn exec_axon_mission_watch(
        &self,
        session_id: &str,
        args: &Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        if self.subagent_depth >= MAX_SUBAGENT_DEPTH {
            return Ok(tool_err(format!(
                "recursive axon_mission_watch invocation forbidden (max_depth={MAX_SUBAGENT_DEPTH})"
            )));
        }
        if self.require_engine().is_err() {
            return Ok(tool_err(
                "axon_mission_watch requires an active Axon compute engine (:4771); local fallback is disabled. Start/connect Axon :4771 and retry.",
            ));
        }
        let raw_id = non_empty_str(args, &["mission_id", "missionId"]).unwrap_or("");
        let mission_id = match validate_safe_engine_id(raw_id, "mission_id") {
            Ok(id) => id.to_string(),
            Err(err) => return Ok(tool_err(err.to_string())),
        };
        let timeout_ms = args
            .get("timeout_ms")
            .or_else(|| args.get("timeoutMs"))
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MISSION_WATCH_TIMEOUT_MS)
            .min(MAX_MISSION_WATCH_TIMEOUT_MS);
        match self
            .engine_mission_watch(session_id, &mission_id, timeout_ms)
            .await
        {
            Ok(snap) => Ok(snapshot_summary_output("watch", &snap)),
            Err(err) => Ok(tool_err(format!(
                "axon_mission_watch failed on Axon compute engine (:4771); local fallback is disabled: {err}"
            ))),
        }
    }

    /// HTTP helper validating and executing `POST /v1/engine/mission`.
    pub async fn engine_mission_http(
        &self,
        args: &Value,
    ) -> Result<AxonMissionSnapshot, SomaError> {
        let session_id = non_empty_str(args, &["session_id", "sessionId"])
            .ok_or_else(|| SomaError::InvalidRequest("session_id is required".to_string()))?;
        let ws = self.ops.workspace_root().display().to_string();
        let (_, mcp_args) = build_axon_mission_mcp_args(session_id, &ws, args)
            .map_err(SomaError::InvalidRequest)?;
        self.engine_mission(session_id, mcp_args).await
    }

    /// HTTP helper parsing query params for `GET /v1/engine/mission/{id}`.
    pub async fn engine_mission_watch_http(
        &self,
        mission_id: &str,
        query: &str,
    ) -> Result<AxonMissionSnapshot, SomaError> {
        let mut session_id = None::<String>;
        let mut timeout_ms = DEFAULT_MISSION_WATCH_TIMEOUT_MS;
        for part in query.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                let val = v.trim();
                if k == "session_id" && !val.is_empty() {
                    session_id = Some(val.to_string());
                } else if k == "timeout_ms"
                    && let Ok(ms) = val.parse::<u64>()
                {
                    timeout_ms = ms.min(MAX_MISSION_WATCH_TIMEOUT_MS);
                }
            }
        }
        let sid = session_id.ok_or_else(|| {
            SomaError::InvalidRequest("session_id query parameter is required".to_string())
        })?;
        self.engine_mission_watch(&sid, mission_id, timeout_ms)
            .await
    }
}
