use std::time::{SystemTime, UNIX_EPOCH};

use super::super::SessionBridge;
use super::super::SubagentExecutionMode;
use crate::{BridgeEvent, SomaError, ToolExecutionOutput};

impl SessionBridge {
    pub(super) async fn exec_subagent_status(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let job_id = args
            .get("job_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if job_id.is_empty() {
            return Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some("subagent_status requires non-empty 'job_id'".to_string()),
                duration_ms: 0,
                sandbox_probe: None,
            });
        }
        if let Some(local_job) = self.subagent_jobs.read().get(job_id).cloned()
            && local_job.mode == SubagentExecutionMode::LocalInProcess
        {
            if local_job.is_terminal() {
                self.fire_subagent_stop_if_needed(session_id, job_id);
            }
            let payload = serde_json::to_value(&local_job).unwrap_or(serde_json::Value::Null);
            return Ok(ToolExecutionOutput {
                ok: true,
                output_preview: serde_json::to_string_pretty(&payload)
                    .unwrap_or_else(|_| payload.to_string()),
                offloaded_handle: None,
                unified_diff: None,
                error: None,
                duration_ms: 0,
                sandbox_probe: None,
            });
        }
        match self.engine_job_status(job_id).await {
            Ok(val) => {
                let status = val
                    .get("status")
                    .or_else(|| val.get("job").and_then(|j| j.get("status")))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let summary = val
                    .get("result")
                    .and_then(|r| r.get("fullText"))
                    .or_else(|| val.get("error"))
                    .and_then(serde_json::Value::as_str)
                    .map(|s| s.chars().take(240).collect::<String>());
                self.update_remote_job_tracking(session_id, job_id, &status, &val);
                self.emit(BridgeEvent::SubagentStatusUpdated {
                    session_id: session_id.to_string(),
                    job_id: job_id.to_string(),
                    status,
                    summary,
                });
                Ok(ToolExecutionOutput {
                    ok: true,
                    output_preview: serde_json::to_string_pretty(&val)
                        .unwrap_or_else(|_| val.to_string()),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: None,
                    duration_ms: 0,
                    sandbox_probe: None,
                })
            }
            Err(err) => Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some(err.to_string()),
                duration_ms: 0,
                sandbox_probe: None,
            }),
        }
    }

    pub(super) fn partition_local_jobs(
        &self,
        local_ids: &[String],
    ) -> (Vec<serde_json::Value>, Vec<String>) {
        let map = self.subagent_jobs.read();
        let mut ready = Vec::new();
        let mut pending = Vec::new();
        for jid in local_ids {
            if let Some(job) = map.get(jid) {
                if job.is_terminal() {
                    ready.push(serde_json::to_value(job).unwrap_or(serde_json::Value::Null));
                } else {
                    pending.push(jid.clone());
                }
            } else {
                ready.push(serde_json::json!({
                    "job_id": jid,
                    "status": "unknown",
                    "error": "local subagent job not found",
                }));
            }
        }
        (ready, pending)
    }

    pub(super) fn update_remote_job_tracking(
        &self,
        session_id: &str,
        job_id: &str,
        status: &str,
        val: &serde_json::Value,
    ) {
        let is_terminal = matches!(status, "completed" | "failed" | "cancelled" | "timed_out");
        let newly_terminal = {
            let mut map = self.subagent_jobs.write();
            if let Some(job) = map.get_mut(job_id) {
                let was_term = job.is_terminal();
                job.status = status.to_string();
                if job.worktree_path.is_none() {
                    job.worktree_path = val
                        .get("worktree")
                        .and_then(|w| w.get("path"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                }
                if is_terminal && !was_term {
                    job.finished_at_ms = Some(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |d| d.as_millis() as u64),
                    );
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if newly_terminal {
            if status == "completed" {
                self.subagent_guard.write().record_success(1, 0, 0);
            } else {
                self.subagent_guard
                    .write()
                    .record_failure(1, 0, 0, Some(status.to_string()));
            }
            self.fire_subagent_stop_if_needed(session_id, job_id);
        }
    }
}
