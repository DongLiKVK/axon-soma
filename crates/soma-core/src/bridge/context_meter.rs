//! Session context-window occupancy calculation and thin interactive terminal bridge adapters.

use axon_protocol::context_meter::ContextOccupancyBreakdown;
use serde::{Deserialize, Serialize};

use crate::pty_manager::{TerminalOutputChunk, TerminalSize};
use crate::{PermissionMode, SessionBridge, SomaError};

/// Default fallback context window size when no per-model override is configured.
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;

/// Default occupancy percentage at which compaction is recommended.
pub const DEFAULT_COMPACTION_THRESHOLD_PCT: f32 = 80.0;

/// Request payload for `POST /v1/sessions/{id}/terminal/write`.
#[derive(Debug, Clone, Deserialize)]
pub struct TerminalWriteRequest {
    pub data: String,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
}

/// Request payload for `POST /v1/sessions/{id}/terminal/resize`.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct TerminalResizeRequest {
    pub cols: u16,
    pub rows: u16,
}

/// Response payload for `POST /v1/sessions/{id}/terminal/write` and `/resize` and `/close`.
#[derive(Debug, Clone, Serialize)]
pub struct TerminalAckResponse {
    pub ok: bool,
}

impl SessionBridge {
    /// Computes the current [`ContextOccupancyBreakdown`] for `session_id`.
    /// Wave 2 Slice W2-C replaces the baseline stub with full prompt/usage/profile breakdown.
    pub fn context_meter(&self, session_id: &str) -> Result<ContextOccupancyBreakdown, SomaError> {
        let _ = self.resume_session(session_id)?;
        Ok(ContextOccupancyBreakdown::compute(
            DEFAULT_CONTEXT_WINDOW_TOKENS,
            0,
            0,
            0,
            0,
            DEFAULT_COMPACTION_THRESHOLD_PCT,
        ))
    }

    fn session_permission_mode_or_default(&self, session_id: &str) -> PermissionMode {
        self.resume_session(session_id)
            .map(|d| d.summary.permission_mode)
            .unwrap_or(PermissionMode::SafeAuto)
    }

    /// Writes `req.data` to the persistent interactive terminal for `session_id`, spawning it if needed.
    pub fn terminal_write(
        &self,
        session_id: &str,
        req: TerminalWriteRequest,
    ) -> Result<TerminalAckResponse, SomaError> {
        let perm = self.session_permission_mode_or_default(session_id);
        let ws = self.ops.workspace_root();
        let size = match (req.cols, req.rows) {
            (Some(cols), Some(rows)) if cols > 0 && rows > 0 => Some(TerminalSize { cols, rows }),
            _ => None,
        };
        if perm == PermissionMode::PlanOnly {
            return Err(SomaError::InvalidRequest(
                "terminal write rejected: session is in plan_only permission mode".to_string(),
            ));
        }
        let _ = self.terminals.open_or_get(session_id, &ws, size)?;
        self.terminals
            .write_stdin(session_id, perm, req.data.as_bytes())?;
        Ok(TerminalAckResponse { ok: true })
    }

    /// Reads incremental terminal output starting at byte `offset` for `session_id`.
    pub fn terminal_poll(
        &self,
        session_id: &str,
        offset: u64,
    ) -> Result<TerminalOutputChunk, SomaError> {
        let ws = self.ops.workspace_root();
        let _ = self.terminals.open_or_get(session_id, &ws, None)?;
        self.terminals.read_since(session_id, offset)
    }

    /// Updates the stored terminal viewport dimensions for `session_id`.
    pub fn terminal_resize(
        &self,
        session_id: &str,
        req: TerminalResizeRequest,
    ) -> Result<TerminalAckResponse, SomaError> {
        let size = TerminalSize {
            cols: req.cols,
            rows: req.rows,
        };
        self.terminals.resize(session_id, size)?;
        Ok(TerminalAckResponse { ok: true })
    }

    /// Closes the persistent interactive terminal for `session_id`.
    pub fn terminal_close(&self, session_id: &str) -> Result<TerminalAckResponse, SomaError> {
        self.terminals.close(session_id)?;
        Ok(TerminalAckResponse { ok: true })
    }
}
