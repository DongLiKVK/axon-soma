use std::time::{SystemTime, UNIX_EPOCH};

use axon_budget::CallUsageRecord;
use axon_protocol::{SegmentKind, UsageProvenance};
use axon_session::RolloutEvent;
use url::{Host, Url};

use crate::{BridgeEvent, SessionBridge};

use super::types::{
    CollectedTelemetry, HarnessTaxInput, HarnessTaxSummary, HeadlessEvent, HeadlessRunReport,
};

pub(super) fn provenance_label(provenance: UsageProvenance) -> &'static str {
    match provenance {
        UsageProvenance::RealProviderReceipt => "real_provider_receipt",
        UsageProvenance::SimulatedMockServer => "simulated_mock_server",
        UsageProvenance::EstimatedUnavailable => "estimated_unavailable",
    }
}

fn is_loopback_or_unspecified_endpoint(endpoint_url: &str) -> bool {
    let Ok(parsed) = Url::parse(endpoint_url.trim()) else {
        return false;
    };
    match parsed.host() {
        Some(Host::Domain(domain)) => {
            let lower = domain.to_ascii_lowercase();
            lower == "localhost" || lower.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => false,
    }
}

fn is_mock_provider_id(provider_id: &str) -> bool {
    let lower = provider_id.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "mock" | "simulated" | "offline" | "local-mock"
    ) || lower.starts_with("mock-")
        || lower.starts_with("mock_")
        || lower.starts_with("sim-")
}

/// Prevents loopback/mock gateways from ever reporting `RealProviderReceipt`.
pub(super) fn enforce_honest_provenance<F>(gw: &mut axon_gateway::GatewayConfig, env_lookup: &F)
where
    F: Fn(&str) -> Option<String>,
{
    let is_mock_target = is_loopback_or_unspecified_endpoint(&gw.endpoint_url)
        || is_mock_provider_id(&gw.provider_id);
    if is_mock_target {
        gw.expected_provenance = UsageProvenance::SimulatedMockServer;
    }

    if let Some(raw) = env_lookup("SOMA_USAGE_PROVENANCE") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "simulated_mock_server" => {
                gw.expected_provenance = UsageProvenance::SimulatedMockServer;
            }
            "estimated_unavailable" => {
                gw.expected_provenance = UsageProvenance::EstimatedUnavailable;
            }
            "real_provider_receipt" if !is_mock_target => {
                gw.expected_provenance = UsageProvenance::RealProviderReceipt;
            }
            _ => {}
        }
    }
}

fn aggregate_usage_provenance(
    dry_run: bool,
    run_calls: &[CallUsageRecord],
    fallback_provenance: Option<UsageProvenance>,
) -> String {
    if dry_run {
        return "plan_only".to_string();
    }
    if !run_calls.is_empty() {
        if run_calls
            .iter()
            .any(|c| c.provenance == UsageProvenance::SimulatedMockServer)
        {
            return "simulated_mock_server".to_string();
        }
        if run_calls
            .iter()
            .any(|c| c.provenance == UsageProvenance::EstimatedUnavailable)
        {
            return "estimated_unavailable".to_string();
        }
        return "real_provider_receipt".to_string();
    }
    fallback_provenance
        .map(|p| provenance_label(p).to_string())
        .unwrap_or_else(|| "none".to_string())
}

pub(super) fn build_harness_tax_summary(input: HarnessTaxInput<'_>) -> HarnessTaxSummary {
    let input_tokens: u64 = input.run_calls.iter().filter_map(|c| c.input_tokens).sum();
    let cached_tokens: u64 = input
        .run_calls
        .iter()
        .filter_map(|c| c.cached_input_tokens)
        .sum();
    let output_tokens: u64 = input.run_calls.iter().filter_map(|c| c.output_tokens).sum();
    let cache_hit_rate_pct = if input_tokens > 0 {
        Some((cached_tokens as f64 / input_tokens as f64) * 100.0)
    } else {
        None
    };
    let (first_round_prefix_bytes, first_round_prefix_sha256) = match input.first_prompt_plan {
        Some((bytes, sha)) => (Some(bytes), Some(sha)),
        None => (None, None),
    };
    let first_round_prompt_bytes =
        first_round_prefix_bytes.map(|pb| pb.saturating_add(input.prompt_bytes as u64));

    HarnessTaxSummary {
        total_rounds: input.run_calls.len() as u64,
        first_round_prompt_bytes,
        first_round_prefix_bytes,
        first_round_prefix_sha256,
        first_round_plan_fingerprint: input.plan_fingerprint,
        active_tool_count: input.active_tool_count,
        input_tokens,
        cached_tokens,
        output_tokens,
        cache_hit_rate_pct,
        usage_provenance: aggregate_usage_provenance(
            input.dry_run,
            input.run_calls,
            input.fallback_provenance,
        ),
        tool_call_count: input.tool_call_count,
        tool_failure_count: input.tool_failure_count,
        wall_clock_ms: input.wall_clock_ms,
    }
}

pub(super) fn last_assistant_has_unexecuted_tool_calls(
    bridge: &SessionBridge,
    session_id: &str,
) -> bool {
    let Ok(detail) = bridge.resume_session(session_id) else {
        return false;
    };
    for rec in detail.records.iter().rev() {
        if let RolloutEvent::TurnAppended { segments, .. } = &rec.event {
            return segments.last().is_some_and(|seg| {
                seg.kind == SegmentKind::AssistantMessage && !seg.tool_calls.is_empty()
            });
        }
    }
    false
}

pub(super) fn empty_error_harness_tax(
    wall_clock_ms: u64,
    usage_provenance: &str,
) -> HarnessTaxSummary {
    HarnessTaxSummary {
        usage_provenance: usage_provenance.to_string(),
        wall_clock_ms,
        ..HarnessTaxSummary::default()
    }
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) fn make_event(
    session_id: &str,
    event: &str,
    payload: serde_json::Value,
) -> HeadlessEvent {
    HeadlessEvent {
        event: event.to_string(),
        timestamp_ms: now_ms(),
        session_id: session_id.to_string(),
        payload,
    }
}

pub(super) fn build_error_report(
    exit_code: i32,
    session_id: String,
    model_id: String,
    permission_mode: String,
    error: String,
    mut events: Vec<HeadlessEvent>,
    harness_tax: HarnessTaxSummary,
) -> HeadlessRunReport {
    events.push(make_event(
        &session_id,
        "final",
        serde_json::json!({
            "ok": false,
            "exit_code": exit_code,
            "dry_run": false,
            "error": error,
            "harness_tax": harness_tax,
        }),
    ));
    HeadlessRunReport {
        ok: false,
        exit_code,
        dry_run: false,
        session_id,
        model_id,
        permission_mode,
        output_text: None,
        error: Some(error),
        harness_tax: Some(harness_tax),
        worktree: None,
        schema_valid: None,
        estimated_cost_usd: None,
        events,
    }
}

pub(super) fn map_bridge_event(event: BridgeEvent, telemetry: &mut CollectedTelemetry) {
    match event {
        BridgeEvent::PromptPlanned {
            session_id,
            turn_index,
            plan_id,
            prefix_sha256,
            prefix_bytes,
            compacted,
            folded_segments,
        } => {
            if telemetry.first_prompt_plan.is_none() {
                telemetry.first_prompt_plan = Some((prefix_bytes, prefix_sha256.clone()));
            }
            telemetry.events.push(make_event(
                &session_id,
                "prompt_plan",
                serde_json::json!({
                    "turn_index": turn_index,
                    "plan_id": plan_id.to_string(),
                    "prefix_sha256": prefix_sha256,
                    "prefix_bytes": prefix_bytes,
                    "compacted": compacted,
                    "folded_segments": folded_segments,
                }),
            ));
        }
        BridgeEvent::ToolCallProposed {
            session_id,
            call_id,
            tool_name,
            access_mode,
            arguments_preview,
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "tool_call",
                serde_json::json!({
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "access_mode": access_mode,
                    "arguments_preview": arguments_preview,
                }),
            ));
        }
        BridgeEvent::ToolCallFinished {
            session_id,
            call_id,
            tool_name,
            ok,
            output_preview,
            offloaded_handle,
            unified_diff,
            sandbox_probe,
        } => {
            telemetry.tool_call_count += 1;
            if !ok {
                telemetry.tool_failure_count += 1;
            }
            telemetry.events.push(make_event(
                &session_id,
                "tool_result",
                serde_json::json!({
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "ok": ok,
                    "output_preview": output_preview,
                    "offloaded_handle": offloaded_handle,
                    "has_diff": unified_diff.is_some(),
                    "sandbox_probe": sandbox_probe,
                }),
            ));
        }
        BridgeEvent::CallUsageRecorded { session_id, record } => {
            telemetry.events.push(make_event(
                &session_id,
                "usage_call",
                serde_json::to_value(record).unwrap_or(serde_json::Value::Null),
            ));
        }
        BridgeEvent::CompactionStarted {
            session_id,
            compaction_id,
            turn_index,
            trigger_reason,
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "compaction",
                serde_json::json!({
                    "phase": "started",
                    "compaction_id": compaction_id,
                    "turn_index": turn_index,
                    "trigger_reason": trigger_reason,
                }),
            ));
        }
        BridgeEvent::CompactionFinished {
            session_id,
            compaction_id,
            turn_index,
            status,
            fold_id,
            detail,
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "compaction",
                serde_json::json!({
                    "phase": "finished",
                    "compaction_id": compaction_id,
                    "turn_index": turn_index,
                    "status": status,
                    "fold_id": fold_id,
                    "detail": detail,
                }),
            ));
        }
        BridgeEvent::ApprovalRequested { .. } => {
            telemetry.approval_blocked = true;
        }
        BridgeEvent::TurnCompleted {
            session_id,
            turn_index,
            usage,
            ..
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "turn_round_completed",
                serde_json::json!({
                    "turn_index": turn_index,
                    "usage": usage,
                }),
            ));
        }
        BridgeEvent::TurnFailed {
            session_id,
            turn_index,
            error,
        } => {
            telemetry.turn_failed_reason = Some(error.clone());
            telemetry.events.push(make_event(
                &session_id,
                "turn_failed",
                serde_json::json!({
                    "turn_index": turn_index,
                    "error": error,
                }),
            ));
        }
        _ => {}
    }
}
