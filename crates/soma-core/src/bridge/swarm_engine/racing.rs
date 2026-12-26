use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use axon_observability::{TraceEventKind, TraceLevel, TraceSink};

use super::super::SessionBridge;
use super::super::local_subagent::{BestOfNSelectionReport, evaluate_worktree_candidates};
use super::super::session_ops::validate_session_id;
use super::engine_proxy::fetch_engine_status_with_v1_fallback;
use crate::{BridgeEvent, SomaError};

impl SessionBridge {
    /// Evaluates `:4771` slot health telemetry and returns healthy rankings, exclusions,
    /// degradation diagnostics, and the recommended zero-cost local/LAN coprocessor.
    ///
    /// Never fails with HTTP 500 when `:4771` is unconfigured or offline; returns
    /// `standalone_mode = true` cleanly instead.
    pub async fn healthy_slots(
        &self,
        role: Option<&str>,
        task_profile: Option<&str>,
    ) -> crate::HealthySlotsResponse {
        let captured_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let coprocessor_enabled = self.local_coprocessor_enabled();
        let standalone = |reason: String| crate::HealthySlotsResponse {
            online: false,
            standalone_mode: true,
            mode: "standalone_mode".to_string(),
            reason: Some(reason),
            writer: None,
            readonly: None,
            selected: None,
            local_coprocessor: None,
            local_coprocessor_enabled: coprocessor_enabled,
            captured_at_ms,
        };

        let Some(engine) = &self.engine else {
            return standalone("axon-rs :4771 engine is not configured".to_string());
        };
        let status = match fetch_engine_status_with_v1_fallback(engine).await {
            Ok(st) if st.ok => st,
            Ok(_) => {
                return standalone("axon-rs :4771 engine reported ok=false".to_string());
            }
            Err(err) => {
                return standalone(format!("axon-rs :4771 engine offline: {err}"));
            }
        };

        let writer = crate::select_healthy_slots(&status, "writer", task_profile);
        let readonly = crate::select_healthy_slots(&status, "readonly", task_profile);
        let selected = match role.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) if r.eq_ignore_ascii_case("readonly") => readonly.clone(),
            _ => writer.clone(),
        };
        let local_coprocessor = crate::pick_local_coprocessor_slot(&status);
        crate::HealthySlotsResponse {
            online: true,
            standalone_mode: false,
            mode: "pool_connected".to_string(),
            reason: None,
            writer: Some(writer),
            readonly: Some(readonly),
            selected: Some(selected),
            local_coprocessor,
            local_coprocessor_enabled: coprocessor_enabled,
            captured_at_ms,
        }
    }

    /// Validates a parallel plan execution DAG for `session_id` without mutating workspace files.
    pub fn validate_session_plan_dag(
        &self,
        session_id: &str,
        req: crate::ValidatePlanDagRequest,
    ) -> Result<crate::ValidatePlanDagResponse, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        Ok(match crate::validate_plan_dag(&req.slices) {
            Ok(dag) => crate::ValidatePlanDagResponse {
                ok: true,
                valid: true,
                dag: Some(dag),
                error: None,
                message: None,
            },
            Err(err) => {
                let message = err.to_string();
                crate::ValidatePlanDagResponse {
                    ok: false,
                    valid: false,
                    dag: None,
                    error: Some(err),
                    message: Some(message),
                }
            }
        })
    }

    /// Synchronously evaluates 2..=3 isolated git worktree candidates and records the report.
    ///
    /// Guarantees `auto_merged = false`; merging still requires explicit confirmation.
    pub fn race_worktree_candidates_blocking(
        &self,
        session_id: &str,
        req: crate::RaceWorktreeRequest,
    ) -> Result<BestOfNSelectionReport, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let report =
            evaluate_worktree_candidates(&req.candidates, &req.verify_command, req.timeout_ms)?;
        self.record_and_emit_race_report(session_id, report.clone())?;
        Ok(report)
    }

    /// Asynchronously evaluates 2..=3 isolated git worktree candidates off the Tokio worker thread,
    /// records the report on the session, and broadcasts `BridgeEvent::BestOfNRaceCompleted`.
    pub async fn race_worktree_candidates(
        &self,
        session_id: &str,
        req: crate::RaceWorktreeRequest,
    ) -> Result<BestOfNSelectionReport, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let candidates = req.candidates;
        let verify_command = req.verify_command;
        let timeout_ms = req.timeout_ms;
        let report = tokio::task::spawn_blocking(move || {
            evaluate_worktree_candidates(&candidates, &verify_command, timeout_ms)
        })
        .await
        .map_err(|err| SomaError::Io(format!("best-of-n race task join failed: {err}")))??;
        self.record_and_emit_race_report(session_id, report.clone())?;
        Ok(report)
    }

    fn record_and_emit_race_report(
        &self,
        session_id: &str,
        report: BestOfNSelectionReport,
    ) -> Result<(), SomaError> {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let mut fields = BTreeMap::new();
        fields.insert(
            "evaluated_count".to_string(),
            serde_json::json!(report.evaluated_count),
        );
        fields.insert(
            "auto_merged".to_string(),
            serde_json::json!(report.auto_merged),
        );
        fields.insert(
            "winner_id".to_string(),
            serde_json::json!(report.winner.as_ref().map(|w| w.candidate_id.as_str())),
        );
        {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            active.last_race_report = Some(report.clone());
            let _ = active.trace.emit(
                TraceLevel::Info,
                ts_ms,
                TraceEventKind::Custom {
                    name: "race.completed".to_string(),
                    fields,
                },
            );
        }
        self.emit(BridgeEvent::BestOfNRaceCompleted {
            session_id: session_id.to_string(),
            report,
        });
        Ok(())
    }
}
