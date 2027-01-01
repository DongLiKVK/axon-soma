use std::fs;

use axon_session::{RolloutEvent, SessionLedger};

use super::{SessionBridge, validate_session_id};
use crate::SomaError;

impl SessionBridge {
    /// Deletes an empty persisted session (`turn_count == 0`, excluding `"default"`).
    /// Returns `Err` if the session has recorded turns, pending approvals, or an in-flight turn.
    pub fn delete_empty_session(&self, session_id: &str) -> Result<bool, SomaError> {
        validate_session_id(session_id)?;
        if session_id == "default" {
            return Err(SomaError::InvalidRequest(
                "cannot auto-delete the 'default' session".to_string(),
            ));
        }
        if self.active_cancels.read().contains_key(session_id) {
            return Err(SomaError::InvalidRequest(format!(
                "cannot delete session '{session_id}' while a turn is running"
            )));
        }

        let session_path = self.session_path(session_id);
        let trace_path = self.trace_path(session_id);
        let spine_path = self.spine_log_path(session_id);
        let shadow_dir = self.config.data_dir.join("shadow").join(session_id);
        let checkpoint_dir = self.config.data_dir.join("checkpoints").join(session_id);

        let mut sessions = self.sessions.write();
        if let Some(active) = sessions.get(session_id) {
            if active.summary().turn_count > 0
                || active
                    .ledger
                    .records()
                    .iter()
                    .any(|rec| matches!(rec.event, RolloutEvent::TurnAppended { .. }))
            {
                return Err(SomaError::InvalidRequest(format!(
                    "cannot delete non-empty session '{session_id}'"
                )));
            }
            if !active.pending_approvals.is_empty() {
                return Err(SomaError::InvalidRequest(format!(
                    "cannot delete session '{session_id}' with pending approvals"
                )));
            }
        } else if session_path.exists() {
            let ledger = SessionLedger::open_replay(&session_path)?;
            if ledger
                .records()
                .iter()
                .any(|rec| matches!(rec.event, RolloutEvent::TurnAppended { .. }))
            {
                return Err(SomaError::InvalidRequest(format!(
                    "cannot delete non-empty session '{session_id}'"
                )));
            }
        } else {
            return Ok(false);
        }

        self.clear_permission(session_id)?;
        sessions.remove(session_id);

        for file in [&session_path, &trace_path, &spine_path] {
            if file.exists() {
                let _ = fs::remove_file(file);
            }
        }
        for dir in [&shadow_dir, &checkpoint_dir] {
            if dir.exists() {
                let _ = fs::remove_dir_all(dir);
            }
        }
        Ok(true)
    }
}
