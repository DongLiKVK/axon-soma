//! Session context-window occupancy calculation and thin interactive terminal bridge adapters.

use std::collections::HashSet;

use axon_budget::CallUsagePurpose;
use axon_protocol::context_meter::ContextOccupancyBreakdown;
use axon_protocol::{CanonicalSegment, SegmentKind};
use axon_session::{RolloutEvent, RolloutRecord};
use serde::{Deserialize, Serialize};

use crate::model_profile::find_model_profile;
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

#[derive(Debug, Clone, Copy, Default)]
struct BucketTokens {
    system: u64,
    tools: u64,
    messages: u64,
    memory: u64,
}

impl BucketTokens {
    fn total(self) -> u64 {
        self.system
            .saturating_add(self.tools)
            .saturating_add(self.messages)
            .saturating_add(self.memory)
    }

    fn add_segment(&mut self, kind: SegmentKind, content_tokens: u64, tool_call_tokens: u64) {
        match kind {
            SegmentKind::System | SegmentKind::Developer => {
                self.system = self.system.saturating_add(content_tokens);
            }
            SegmentKind::ToolOutput => {
                self.tools = self.tools.saturating_add(content_tokens);
            }
            SegmentKind::MemoryRecall => {
                self.memory = self.memory.saturating_add(content_tokens);
            }
            SegmentKind::UserMessage
            | SegmentKind::AssistantMessage
            | SegmentKind::CompactedSummary
            | SegmentKind::AttachmentContext => {
                self.messages = self.messages.saturating_add(content_tokens);
            }
        }
        if tool_call_tokens > 0 {
            self.tools = self.tools.saturating_add(tool_call_tokens);
        }
    }
}

fn estimate_str_tokens(text: &str) -> u64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    (trimmed.len() as u64).div_ceil(4)
}

fn estimate_segment_tokens(seg: &CanonicalSegment) -> (u64, u64) {
    let content_tokens = estimate_str_tokens(&seg.content);
    let mut tool_call_tokens = 0u64;
    for tc in &seg.tool_calls {
        tool_call_tokens = tool_call_tokens
            .saturating_add(estimate_str_tokens(&tc.tool_name))
            .saturating_add(estimate_str_tokens(&tc.arguments_json));
    }
    (content_tokens, tool_call_tokens)
}

fn estimate_rollout_buckets(records: &[RolloutRecord]) -> (BucketTokens, bool) {
    let mut active: Vec<(String, SegmentKind, u64, u64)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut folded_after_usage = false;

    for rec in records {
        match &rec.event {
            RolloutEvent::TurnAppended { segments, .. } => {
                for seg in segments {
                    if seen.insert(seg.segment_id.clone()) {
                        let (content_toks, tool_toks) = estimate_segment_tokens(seg);
                        active.push((seg.segment_id.clone(), seg.kind, content_toks, tool_toks));
                    }
                }
            }
            RolloutEvent::ToolResultRecorded { result, .. } => {
                let id = format!("tool-result-{}", result.call_id);
                if seen.insert(id.clone()) {
                    let output_str = result.output.to_string();
                    let err_toks = result.error.as_deref().map_or(0, estimate_str_tokens);
                    let toks = estimate_str_tokens(&result.tool_name)
                        .saturating_add(estimate_str_tokens(&output_str))
                        .saturating_add(err_toks);
                    active.push((id, SegmentKind::ToolOutput, toks, 0));
                }
            }
            RolloutEvent::ContextFolded {
                replaced_segment_ids,
                summary_segment,
                ..
            } => {
                let replaced: HashSet<&str> =
                    replaced_segment_ids.iter().map(String::as_str).collect();
                active.retain(|(id, _, _, _)| !replaced.contains(id.as_str()));
                if seen.insert(summary_segment.segment_id.clone()) {
                    let (content_toks, tool_toks) = estimate_segment_tokens(summary_segment);
                    active.push((
                        summary_segment.segment_id.clone(),
                        summary_segment.kind,
                        content_toks,
                        tool_toks,
                    ));
                }
                folded_after_usage = true;
            }
            RolloutEvent::UsageRecorded { .. } => {
                folded_after_usage = false;
            }
            _ => {}
        }
    }

    let mut buckets = BucketTokens::default();
    for (_, kind, content_toks, tool_toks) in active {
        buckets.add_segment(kind, content_toks, tool_toks);
    }
    (buckets, folded_after_usage)
}

impl SessionBridge {
    /// Computes the current [`ContextOccupancyBreakdown`] for `session_id`.
    pub fn context_meter(&self, session_id: &str) -> Result<ContextOccupancyBreakdown, SomaError> {
        let detail = self.resume_session(session_id)?;
        let cfg = self.config_view().config;
        let active_gw = self.gateway.read().clone();
        let session_tier = self
            .sessions
            .read()
            .get(session_id)
            .map_or(axon_gateway::ModelTier::Executor, |s| s.model_tier);

        let raw_model = detail.summary.model_id.trim();
        let raw_provider = detail.summary.provider_id.trim();
        let is_placeholder_model =
            raw_model.is_empty() || matches!(raw_model, "axon-default" | "unconfigured");
        let is_placeholder_provider =
            raw_provider.is_empty() || matches!(raw_provider, "axon-local" | "unconfigured");

        let base_model = if is_placeholder_model && let Some(ref gw) = active_gw {
            gw.client.config().default_model.clone()
        } else {
            detail.summary.model_id.clone()
        };
        let effective_model = self.resolve_effective_model_for_tier(session_tier, &base_model);
        let effective_provider = if is_placeholder_provider && let Some(ref gw) = active_gw {
            gw.client.config().provider_id.clone()
        } else {
            detail.summary.provider_id.clone()
        };
        let effective_endpoint = active_gw
            .as_ref()
            .map(|gw| gw.client.config().endpoint_url.as_str());

        let profile =
            find_model_profile(&cfg.model_profiles, &effective_provider, &effective_model).or_else(
                || {
                    if effective_provider != detail.summary.provider_id
                        || effective_model != detail.summary.model_id
                    {
                        find_model_profile(
                            &cfg.model_profiles,
                            &detail.summary.provider_id,
                            &detail.summary.model_id,
                        )
                    } else {
                        None
                    }
                },
            );
        let explicit = profile
            .and_then(|p| p.context_window_tokens)
            .filter(|&tokens| tokens > 0);
        let window_tokens = axon_gateway::resolve_context_window_tokens(
            effective_endpoint,
            &effective_model,
            explicit,
            DEFAULT_CONTEXT_WINDOW_TOKENS,
        );

        let (mut buckets, folded_after_usage) = estimate_rollout_buckets(&detail.records);

        if !folded_after_usage && let Ok(usage) = self.usage_calls(session_id) {
            let latest_input = usage
                .calls
                .iter()
                .rev()
                .find(|c| {
                    matches!(
                        c.purpose,
                        CallUsagePurpose::Turn | CallUsagePurpose::ToolRound
                    ) && c.input_tokens.is_some_and(|n| n > 0)
                })
                .or_else(|| {
                    usage
                        .calls
                        .iter()
                        .rev()
                        .find(|c| c.input_tokens.is_some_and(|n| n > 0))
                })
                .and_then(|c| c.input_tokens);

            if let Some(actual_in) = latest_input {
                let est_total = buckets.total();
                if actual_in > est_total {
                    let delta = actual_in.saturating_sub(est_total);
                    if buckets.system == 0 {
                        buckets.system = buckets.system.saturating_add(delta);
                    } else {
                        buckets.messages = buckets.messages.saturating_add(delta);
                    }
                }
            }
        }

        Ok(ContextOccupancyBreakdown::compute(
            window_tokens,
            buckets.system,
            buckets.tools,
            buckets.messages,
            buckets.memory,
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
