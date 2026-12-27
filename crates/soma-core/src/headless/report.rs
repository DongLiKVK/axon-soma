use std::time::Instant;

use crate::{SomaError, TurnOutcome};

use super::runner::{classify_error_message, classify_turn_error};
use super::telemetry::{
    build_error_report, build_harness_tax_summary, last_assistant_has_unexecuted_tool_calls,
    make_event,
};
use super::types::{
    CollectedTelemetry, EXIT_APPROVAL_BLOCKED, EXIT_GATEWAY_ERROR, EXIT_LIMIT_EXCEEDED, EXIT_OK,
    HarnessTaxInput, HeadlessRunReport, HeadlessWorktreeSummary, PreparedHeadlessSession,
};

pub(super) fn finalize_headless_report(
    prepared: PreparedHeadlessSession,
    turn_result: Result<Result<TurnOutcome, SomaError>, tokio::time::error::Elapsed>,
    telemetry: CollectedTelemetry,
    started: Instant,
) -> HeadlessRunReport {
    let PreparedHeadlessSession {
        bridge,
        session_id,
        model_id,
        permission_mode_str,
        dry_run,
        fallback_provenance,
        effective_max_rounds,
        created_worktree,
        prompt_bytes,
        baseline_usage_calls,
        mut events,
        json_schema,
        timeout_secs,
        max_budget_usd,
        ..
    } = prepared;

    events.extend(telemetry.events);

    let all_usage_calls = bridge
        .usage_calls(&session_id)
        .map(|u| u.calls)
        .unwrap_or_default();
    let run_calls = if baseline_usage_calls <= all_usage_calls.len() {
        &all_usage_calls[baseline_usage_calls..]
    } else {
        &[]
    };
    let wall_clock_ms = started.elapsed().as_millis() as u64;
    let worktree_summary = created_worktree.as_ref().and_then(|(name, wt)| {
        crate::inspect_worktree_diff(&wt.worktree_path, Some(wt.branch.clone()), &[])
            .ok()
            .map(|rev| HeadlessWorktreeSummary {
                name: name.clone(),
                branch: wt.branch.clone(),
                path: rev.worktree_path,
                clean: rev.clean,
                changed_files: rev.changed_files,
                diff_stat: rev.diff_stat,
                diff_preview: rev.diff_preview,
            })
    });
    let total_estimated_cost_usd: f64 = run_calls.iter().filter_map(|c| c.estimated_cost_usd).sum();
    let estimated_cost_opt = (!run_calls.is_empty() && total_estimated_cost_usd > 0.0)
        .then_some(total_estimated_cost_usd);
    // For --max-budget-usd enforcement on simulated/mock CI runs where honest provenance omits
    // real billed USD, compute a separate guard-only estimate without spoofing provenance or
    // `estimated_cost_usd`.
    let pricing_catalog = axon_budget::ModelPricingCatalog::builtin();
    let budget_guard_cost_usd: f64 = run_calls
        .iter()
        .map(|c| {
            c.estimated_cost_usd
                .or_else(|| {
                    pricing_catalog.lookup(&c.model_id).map(|entry| {
                        let t = axon_budget::EffectiveBilledTokens::from_call_record(c);
                        (t.uncached_input_tokens as f64 / 1_000_000.0) * entry.input_per_1m
                            + (t.cached_input_tokens as f64 / 1_000_000.0)
                                * entry.cached_input_per_1m
                            + (t.cache_write_tokens as f64 / 1_000_000.0) * entry.cache_write_per_1m
                            + (t.output_tokens as f64 / 1_000_000.0) * entry.output_per_1m
                    })
                })
                .unwrap_or(0.0)
        })
        .sum();

    match turn_result {
        Err(_) => {
            let harness_tax = build_harness_tax_summary(HarnessTaxInput {
                dry_run,
                prompt_bytes,
                run_calls,
                fallback_provenance,
                first_prompt_plan: telemetry.first_prompt_plan,
                plan_fingerprint: None,
                active_tool_count: None,
                tool_call_count: telemetry.tool_call_count,
                tool_failure_count: telemetry.tool_failure_count,
                wall_clock_ms,
            });
            build_error_report(
                EXIT_LIMIT_EXCEEDED,
                session_id,
                model_id,
                permission_mode_str,
                format!("turn timed out after {timeout_secs}s"),
                events,
                harness_tax,
            )
        }
        Ok(Err(err)) => {
            let exit_code = classify_turn_error(&err);
            let harness_tax = build_harness_tax_summary(HarnessTaxInput {
                dry_run,
                prompt_bytes,
                run_calls,
                fallback_provenance,
                first_prompt_plan: telemetry.first_prompt_plan,
                plan_fingerprint: None,
                active_tool_count: None,
                tool_call_count: telemetry.tool_call_count,
                tool_failure_count: telemetry.tool_failure_count,
                wall_clock_ms,
            });
            build_error_report(
                exit_code,
                session_id,
                model_id,
                permission_mode_str,
                err.to_string(),
                events,
                harness_tax,
            )
        }
        Ok(Ok(outcome)) => {
            let plan_fp = Some(outcome.plan.plan_fingerprint.clone());
            let active_tools = Some(outcome.plan.active_tools.len());
            let first_plan = telemetry.first_prompt_plan.or_else(|| {
                Some((
                    outcome.plan.prefix_bytes,
                    outcome.plan.prefix_sha256.clone(),
                ))
            });
            let harness_tax = build_harness_tax_summary(HarnessTaxInput {
                dry_run,
                prompt_bytes,
                run_calls,
                fallback_provenance,
                first_prompt_plan: first_plan,
                plan_fingerprint: plan_fp,
                active_tool_count: active_tools,
                tool_call_count: telemetry.tool_call_count,
                tool_failure_count: telemetry.tool_failure_count,
                wall_clock_ms,
            });

            let pending_approvals = bridge.list_approvals(&session_id).unwrap_or_default();
            if telemetry.approval_blocked || !pending_approvals.is_empty() {
                let err_msg = format!(
                    "turn blocked awaiting approval ({} pending approval(s))",
                    pending_approvals.len().max(1)
                );
                events.push(make_event(
                    &session_id,
                    "final",
                    serde_json::json!({
                        "ok": false,
                        "exit_code": EXIT_APPROVAL_BLOCKED,
                        "dry_run": dry_run,
                        "pending_approvals": pending_approvals.len(),
                        "error": err_msg,
                        "harness_tax": harness_tax,
                    }),
                ));
                return HeadlessRunReport {
                    ok: false,
                    exit_code: EXIT_APPROVAL_BLOCKED,
                    dry_run,
                    session_id,
                    model_id,
                    permission_mode: permission_mode_str,
                    output_text: outcome.output_text,
                    error: Some(err_msg),
                    harness_tax: Some(harness_tax),
                    worktree: worktree_summary,
                    schema_valid: None,
                    estimated_cost_usd: estimated_cost_opt,
                    events,
                };
            }

            if let Some(reason) = telemetry.turn_failed_reason {
                let exit_code = classify_error_message(&reason);
                return build_error_report(
                    exit_code,
                    session_id,
                    model_id,
                    permission_mode_str,
                    reason,
                    events,
                    harness_tax,
                );
            }

            if !dry_run && last_assistant_has_unexecuted_tool_calls(&bridge, &session_id) {
                let limit = effective_max_rounds.unwrap_or(crate::DEFAULT_MAX_AUTO_TOOL_ROUNDS);
                return build_error_report(
                    EXIT_LIMIT_EXCEEDED,
                    session_id,
                    model_id,
                    permission_mode_str,
                    format!("turn exceeded max tool rounds limit ({limit})"),
                    events,
                    harness_tax,
                );
            }

            if dry_run {
                let plan = &outcome.plan;
                let summary_text = outcome.output_text.unwrap_or_else(|| {
                    format!(
                        "dry-run prompt plan ready (plan_id={}, prefix_bytes={}, stable_segments={}, active_tools={})",
                        plan.plan_id,
                        plan.prefix_bytes,
                        plan.stable_prefix_segments.len(),
                        plan.active_tools.len()
                    )
                });
                events.push(make_event(
                    &session_id,
                    "final",
                    serde_json::json!({
                        "ok": true,
                        "exit_code": EXIT_OK,
                        "dry_run": true,
                        "turn_index": outcome.turn_index,
                        "plan": {
                            "plan_id": plan.plan_id.to_string(),
                            "prefix_sha256": plan.prefix_sha256,
                            "prefix_bytes": plan.prefix_bytes,
                            "plan_fingerprint": plan.plan_fingerprint,
                            "stable_prefix_segments": plan.stable_prefix_segments.len(),
                            "dynamic_suffix_segments": plan.dynamic_suffix_segments.len(),
                            "active_tools": plan.active_tools.len(),
                        },
                        "compacted": outcome.compacted,
                        "output_text": summary_text,
                        "harness_tax": harness_tax,
                        "worktree": worktree_summary,
                    }),
                ));
                return HeadlessRunReport {
                    ok: true,
                    exit_code: EXIT_OK,
                    dry_run: true,
                    session_id,
                    model_id,
                    permission_mode: permission_mode_str,
                    output_text: Some(summary_text),
                    error: None,
                    harness_tax: Some(harness_tax),
                    worktree: worktree_summary,
                    schema_valid: None,
                    estimated_cost_usd: estimated_cost_opt,
                    events,
                };
            }

            // Deterministic --max-budget-usd enforcement (exit code 3).
            if let Some(max_usd) = max_budget_usd
                && budget_guard_cost_usd > max_usd
            {
                let err_msg = format!(
                    "budget exceeded: estimated cost ${budget_guard_cost_usd:.6} > --max-budget-usd ${max_usd:.6}"
                );
                let mut rep = build_error_report(
                    EXIT_LIMIT_EXCEEDED,
                    session_id,
                    model_id,
                    permission_mode_str,
                    err_msg,
                    events,
                    harness_tax,
                );
                rep.output_text = outcome.output_text;
                rep.worktree = worktree_summary;
                rep.estimated_cost_usd = estimated_cost_opt;
                return rep;
            }

            // Deterministic --json-schema validation on final output.
            let schema_valid = if let Some(ref schema) = json_schema {
                let text = outcome.output_text.as_deref().unwrap_or("");
                match crate::json_schema::extract_json_value(text) {
                    Ok(val) => {
                        let errs = crate::json_schema::validate_json_schema(schema, &val);
                        if errs.is_empty() {
                            Some(true)
                        } else {
                            let err_msg = format!(
                                "output failed --json-schema validation: {}",
                                errs.join("; ")
                            );
                            let mut rep = build_error_report(
                                EXIT_GATEWAY_ERROR,
                                session_id,
                                model_id,
                                permission_mode_str,
                                err_msg,
                                events,
                                harness_tax,
                            );
                            rep.output_text = outcome.output_text;
                            rep.worktree = worktree_summary;
                            rep.schema_valid = Some(false);
                            rep.estimated_cost_usd = estimated_cost_opt;
                            return rep;
                        }
                    }
                    Err(err) => {
                        let mut rep = build_error_report(
                            EXIT_GATEWAY_ERROR,
                            session_id,
                            model_id,
                            permission_mode_str,
                            format!("output failed --json-schema extraction: {err}"),
                            events,
                            harness_tax,
                        );
                        rep.output_text = outcome.output_text;
                        rep.worktree = worktree_summary;
                        rep.schema_valid = Some(false);
                        rep.estimated_cost_usd = estimated_cost_opt;
                        return rep;
                    }
                }
            } else {
                None
            };

            events.push(make_event(
                &session_id,
                "final",
                serde_json::json!({
                    "ok": true,
                    "exit_code": EXIT_OK,
                    "dry_run": false,
                    "turn_index": outcome.turn_index,
                    "plan_id": outcome.plan.plan_id.to_string(),
                    "compacted": outcome.compacted,
                    "output_text": outcome.output_text,
                    "usage": outcome.usage,
                    "harness_tax": harness_tax,
                    "worktree": worktree_summary,
                    "schema_valid": schema_valid,
                    "estimated_cost_usd": estimated_cost_opt,
                }),
            ));
            HeadlessRunReport {
                ok: true,
                exit_code: EXIT_OK,
                dry_run: false,
                session_id,
                model_id,
                permission_mode: permission_mode_str,
                output_text: outcome.output_text,
                error: None,
                harness_tax: Some(harness_tax),
                worktree: worktree_summary,
                schema_valid,
                estimated_cost_usd: estimated_cost_opt,
                events,
            }
        }
    }
}
