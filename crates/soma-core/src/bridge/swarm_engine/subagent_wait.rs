use super::super::SessionBridge;
use super::super::SubagentExecutionMode;
use crate::{SomaError, ToolExecutionOutput};

impl SessionBridge {
    pub(super) async fn exec_wait_subagent(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let job_ids: Vec<String> = args
            .get("job_ids")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if job_ids.is_empty() || job_ids.len() > 32 {
            return Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some("wait_subagent requires 1..=32 non-empty job_ids".to_string()),
                duration_ms: 0,
                sandbox_probe: None,
            });
        }
        let mode_str = args
            .get("mode")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or("any");
        let wait_all = match mode_str {
            "any" => false,
            "all" => true,
            other => {
                return Ok(ToolExecutionOutput {
                    ok: false,
                    output_preview: String::new(),
                    offloaded_handle: None,
                    unified_diff: None,
                    error: Some(format!("invalid mode '{other}'; expected 'any' or 'all'")),
                    duration_ms: 0,
                    sandbox_probe: None,
                });
            }
        };
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(30_000)
            .clamp(50, 300_000);

        let mut local_ids = Vec::new();
        let mut remote_ids = Vec::new();
        {
            let map = self.subagent_jobs.read();
            for jid in &job_ids {
                if let Some(job) = map.get(jid) {
                    if job.mode == SubagentExecutionMode::LocalInProcess {
                        local_ids.push(jid.clone());
                    } else {
                        remote_ids.push(jid.clone());
                    }
                } else if jid.starts_with("local_sub_") {
                    local_ids.push(jid.clone());
                } else {
                    remote_ids.push(jid.clone());
                }
            }
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut ready = Vec::new();
        let mut pending = Vec::new();
        let mut timed_out = false;

        if !local_ids.is_empty() && remote_ids.is_empty() {
            loop {
                let (r, p) = self.partition_local_jobs(&local_ids);
                let satisfied = if wait_all {
                    p.is_empty()
                } else {
                    !r.is_empty() || p.is_empty()
                };
                if satisfied {
                    ready = r;
                    pending = p;
                    break;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    ready = r;
                    pending = p;
                    timed_out = true;
                    break;
                }
                let notified = self.subagent_notify.notified();
                let _ = tokio::time::timeout(remaining, notified).await;
            }
        } else if local_ids.is_empty() && !remote_ids.is_empty() {
            let engine = match self.require_engine() {
                Ok(e) => e,
                Err(err) => {
                    return Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: 0,
                        sandbox_probe: None,
                    });
                }
            };
            let wait_mode_str = if wait_all { "all" } else { "any" };
            match engine
                .wait_jobs(&remote_ids, wait_mode_str, timeout_ms)
                .await
            {
                Ok(res) => {
                    timed_out = res
                        .get("timedOut")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if let Some(items) = res.get("ready").and_then(serde_json::Value::as_array) {
                        for item in items {
                            let jid = item
                                .get("jobId")
                                .or_else(|| item.get("job_id"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("unknown")
                                .to_string();
                            let st = item
                                .get("status")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("completed")
                                .to_string();
                            self.update_remote_job_tracking(session_id, &jid, &st, item);
                            ready.push(item.clone());
                        }
                    }
                    if let Some(items) = res.get("pending").and_then(serde_json::Value::as_array) {
                        pending = items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect();
                    }
                }
                Err(err) => {
                    return Ok(ToolExecutionOutput {
                        ok: false,
                        output_preview: String::new(),
                        offloaded_handle: None,
                        unified_diff: None,
                        error: Some(err.to_string()),
                        duration_ms: 0,
                        sandbox_probe: None,
                    });
                }
            }
        } else {
            // Mixed local + remote wait using concurrent tokio::select!.
            let wait_mode_str = if wait_all { "all" } else { "any" };
            let (mut r_local, mut p_local) = self.partition_local_jobs(&local_ids);
            let mut r_remote = Vec::new();
            let mut p_remote = remote_ids.clone();
            if let Some(engine) = &self.engine {
                let rem = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis() as u64;
                if let Ok(res) = engine
                    .wait_jobs(&remote_ids, wait_mode_str, rem.max(50))
                    .await
                {
                    timed_out = res
                        .get("timedOut")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if let Some(items) = res.get("ready").and_then(serde_json::Value::as_array) {
                        for item in items {
                            let jid = item
                                .get("jobId")
                                .or_else(|| item.get("job_id"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("unknown")
                                .to_string();
                            let st = item
                                .get("status")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("completed")
                                .to_string();
                            self.update_remote_job_tracking(session_id, &jid, &st, item);
                            r_remote.push(item.clone());
                        }
                    }
                    if let Some(items) = res.get("pending").and_then(serde_json::Value::as_array) {
                        p_remote = items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect();
                    }
                }
            }
            if wait_all || (r_remote.is_empty() && r_local.is_empty()) {
                loop {
                    let (rl, pl) = self.partition_local_jobs(&local_ids);
                    r_local = rl;
                    p_local = pl;
                    if p_local.is_empty() || (!wait_all && !r_local.is_empty()) {
                        break;
                    }
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if rem.is_zero() {
                        timed_out = true;
                        break;
                    }
                    let notified = self.subagent_notify.notified();
                    let _ = tokio::time::timeout(rem, notified).await;
                }
            }
            ready.extend(r_local);
            ready.extend(r_remote);
            pending.extend(p_local);
            pending.extend(p_remote);
        }

        for jid in &job_ids {
            self.fire_subagent_stop_if_needed(session_id, jid);
        }

        let payload = serde_json::json!({
            "ok": !timed_out,
            "mode": mode_str,
            "timed_out": timed_out,
            "ready": ready,
            "pending": pending,
        });
        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: serde_json::to_string_pretty(&payload)
                .unwrap_or_else(|_| payload.to_string()),
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }
}
