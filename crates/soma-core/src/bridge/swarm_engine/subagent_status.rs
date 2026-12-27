use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const FAILURE_LINEAGE_PATH_ENV: &str = "SOMA_FAILURE_LINEAGE_PATH";

use axon_memory::TrajectoryEventKind;
use axon_observability::{TraceEventKind, TraceLevel, TraceSink};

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
        let transition = {
            let mut map = self.subagent_jobs.write();
            if let Some(job) = map.get_mut(job_id) {
                let was_non_terminal = !job.is_terminal() && job.finished_at_ms.is_none();
                job.status = status.to_string();
                if job.worktree_path.is_none() {
                    job.worktree_path = val
                        .get("worktree")
                        .and_then(|w| w.get("path"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                }
                if is_terminal && was_non_terminal {
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64);
                    job.finished_at_ms = Some(now_ms);
                    if status != "completed" && job.error.is_none() {
                        job.error = val
                            .get("error")
                            .or_else(|| val.get("failure_reason"))
                            .or_else(|| val.get("failureReason"))
                            .and_then(serde_json::Value::as_str)
                            .map(|s| crate::redact_sensitive_text(s.trim()))
                            .filter(|s| !s.is_empty());
                    }
                    Some((job.owned_files.clone(), now_ms))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((owned_files, finished_at_ms)) = transition {
            if status == "completed" {
                self.subagent_guard.write().record_success(1, 0, 0);
            } else {
                self.subagent_guard
                    .write()
                    .record_failure(1, 0, 0, Some(status.to_string()));
            }
            self.record_remote_job_terminal_hooks(
                session_id,
                job_id,
                status,
                val,
                &owned_files,
                finished_at_ms,
            );
            self.fire_subagent_stop_if_needed(session_id, job_id);
        }
    }

    /// Resolves the failure-lineage JSONL path using an explicit env override or workspace default.
    #[must_use]
    pub fn resolve_failure_lineage_path_with_env(
        workspace_root: &Path,
        env_override: Option<&str>,
    ) -> PathBuf {
        env_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                workspace_root
                    .join(".soma")
                    .join("traces")
                    .join("axon-failure-lineage.jsonl")
            })
    }

    fn resolve_failure_lineage_path(&self) -> PathBuf {
        Self::resolve_failure_lineage_path_with_env(
            &self.ops.workspace_root(),
            std::env::var(FAILURE_LINEAGE_PATH_ENV).ok().as_deref(),
        )
    }

    fn record_remote_job_terminal_hooks(
        &self,
        session_id: &str,
        job_id: &str,
        status: &str,
        val: &serde_json::Value,
        owned_files: &[String],
        finished_at_ms: u64,
    ) {
        if let Some(lineage_ev) =
            crate::build_lineage_event_from_job(job_id, status, val, owned_files, finished_at_ms)
        {
            let path = self.resolve_failure_lineage_path();
            if let Err(err) = crate::append_failure_lineage_jsonl(&path, &lineage_ev) {
                self.warn_subagent_hook_diag(
                    session_id,
                    job_id,
                    "lineage_append_failed",
                    &err.to_string(),
                );
            }
        }

        let traj_ev = if status == "completed" {
            self.find_unrecovered_subagent_failure(session_id, owned_files)
                .and_then(|(prior_job_id, prior_code, prior_sig)| {
                    let mut enriched = val.clone();
                    if let Some(obj) = enriched.as_object_mut() {
                        obj.insert(
                            "prior_failure".to_string(),
                            serde_json::json!({
                                "job_id": prior_job_id,
                                "error_code": prior_code,
                                "error_signature": prior_sig,
                            }),
                        );
                    }
                    crate::build_trajectory_event_from_job(
                        session_id,
                        job_id,
                        status,
                        &enriched,
                        owned_files,
                        finished_at_ms,
                    )
                })
        } else {
            crate::build_trajectory_event_from_job(
                session_id,
                job_id,
                status,
                val,
                owned_files,
                finished_at_ms,
            )
        };
        if let Some(ev) = traj_ev
            && let Err(err) = self.record_session_trajectory_event(session_id, ev)
        {
            self.warn_subagent_hook_diag(
                session_id,
                job_id,
                "trajectory_record_failed",
                &err.to_string(),
            );
        }
    }

    fn find_unrecovered_subagent_failure(
        &self,
        session_id: &str,
        owned_files: &[String],
    ) -> Option<(String, String, String)> {
        let wanted: BTreeSet<String> = owned_files
            .iter()
            .map(|f| f.trim().replace('\\', "/"))
            .filter(|f| !f.is_empty())
            .map(|f| format!("owned_file:{f}"))
            .collect();
        if wanted.is_empty() {
            return None;
        }
        let sessions = self.sessions.read();
        let active = sessions.get(session_id)?;
        let mut recovered_keys: BTreeSet<(String, String)> = BTreeSet::new();
        for ev in active.trajectory_events.iter().rev() {
            if ev.tool_name.as_deref() != Some("delegate_subagent") {
                continue;
            }
            if !ev.tags.iter().any(|t| wanted.contains(t)) {
                continue;
            }
            let key = (ev.error_code.clone(), ev.error_signature.clone());
            match ev.kind {
                TrajectoryEventKind::RetryRecovered => {
                    recovered_keys.insert(key);
                }
                TrajectoryEventKind::ToolFailure if !recovered_keys.contains(&key) => {
                    let prior_job = ev
                        .tags
                        .iter()
                        .find_map(|t| t.strip_prefix("job:"))
                        .unwrap_or("")
                        .to_string();
                    return Some((prior_job, key.0, key.1));
                }
                _ => {}
            }
        }
        None
    }

    fn warn_subagent_hook_diag(&self, session_id: &str, job_id: &str, stage: &str, detail: &str) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let mut fields = BTreeMap::new();
        fields.insert(
            "job_id".to_string(),
            serde_json::Value::String(job_id.to_string()),
        );
        fields.insert(
            "stage".to_string(),
            serde_json::Value::String(stage.to_string()),
        );
        fields.insert(
            "detail".to_string(),
            serde_json::Value::String(crate::redact_sensitive_text(detail)),
        );
        if let Some(active) = self.sessions.write().get_mut(session_id) {
            let _ = active.trace.emit(
                TraceLevel::Warn,
                ts_ms,
                TraceEventKind::Custom {
                    name: "subagent.lineage_hook_warn".to_string(),
                    fields,
                },
            );
        }
    }
}
