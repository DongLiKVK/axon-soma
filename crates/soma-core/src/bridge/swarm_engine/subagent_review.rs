use super::super::SessionBridge;
use super::super::inspect_worktree_diff;
use crate::{SomaError, ToolExecutionOutput};

impl SessionBridge {
    pub(super) async fn exec_review_subagent_diff(
        &self,
        _session_id: &str,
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
                error: Some("review_subagent_diff requires non-empty 'job_id'".to_string()),
                duration_ms: 0,
                sandbox_probe: None,
            });
        }
        let tracked = self.subagent_jobs.read().get(job_id).cloned();
        let (mut worktree_path, branch, owned_files) = match tracked {
            Some(job) => (job.worktree_path, job.branch, job.owned_files),
            None => (None, None, Vec::new()),
        };
        if worktree_path.is_none()
            && self.engine.is_some()
            && let Ok(val) = self.engine_job_status(job_id).await
        {
            worktree_path = val
                .get("worktree")
                .and_then(|w| w.get("path"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
        }
        let Some(wt) = worktree_path else {
            return Ok(ToolExecutionOutput {
                ok: false,
                output_preview: String::new(),
                offloaded_handle: None,
                unified_diff: None,
                error: Some(format!(
                    "no isolated worktree recorded for subagent job '{job_id}'"
                )),
                duration_ms: 0,
                sandbox_probe: None,
            });
        };
        match inspect_worktree_diff(std::path::Path::new(&wt), branch, &owned_files) {
            Ok(review) => {
                let unified =
                    (!review.diff_preview.is_empty()).then(|| review.diff_preview.clone());
                let payload = serde_json::to_value(&review).unwrap_or(serde_json::Value::Null);
                Ok(ToolExecutionOutput {
                    ok: true,
                    output_preview: serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| payload.to_string()),
                    offloaded_handle: None,
                    unified_diff: unified,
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
}
