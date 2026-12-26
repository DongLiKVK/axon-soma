use std::path::Path;

use super::expand_at_file_refs;
use crate::runner::now_ms;
use crate::{
    AppState, BridgeHttpClient, FeedKind, SidebarPanel, SlashCommand, prepare_image_attachment,
    usage_provenance_badge,
};
use soma_core::{
    AttachClientRequest, ConfigureGatewayRequest, CreateSessionRequest, ForkSessionRequest,
    GatewayApiFormat, RewindSessionRequest, SubmitTurnRequest, ViewMode,
};

pub(super) async fn execute(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    cmd: SlashCommand,
) -> bool {
    match cmd {
        SlashCommand::Cancel => {
            match client.cancel_turn(session_id).await {
                Ok(res) => {
                    let cancelled = res
                        .get("cancelled")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if cancelled {
                        state.status_line = "Cancelling active turn...".to_string();
                        state.push_feed(
                            FeedKind::System,
                            "CANCEL",
                            "Cancellation requested for active turn.",
                        );
                    } else {
                        state.status_line = "No active turn to cancel".to_string();
                        state.push_feed(FeedKind::System, "CANCEL", "No active turn running.");
                    }
                }
                Err(err) => state.push_feed(FeedKind::Error, "CANCEL ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::SwitchPanel(panel) => {
            state.show_sidebar = true;
            state.set_panel(panel);
            if panel == SidebarPanel::Extensions
                && let Ok(ov) = client.list_extensions().await
            {
                state.apply_extensions_overview(ov);
            } else if panel == SidebarPanel::Usage
                && let Ok(usage) = client.usage_calls(session_id).await
            {
                state.apply_usage_calls(usage);
            }
            false
        }
        SlashCommand::GatewayInfo => {
            match client.gateway_status().await {
                Ok(gw) => {
                    let body = if gw.configured {
                        format!(
                            "{:?} · {} @ {} ({})",
                            gw.api_format,
                            gw.provider_id.as_deref().unwrap_or("-"),
                            gw.endpoint_url.as_deref().unwrap_or("-"),
                            gw.default_model.as_deref().unwrap_or("-")
                        )
                    } else {
                        "Not configured (use Studio Gateway drawer or POST /v1/gateway)".to_string()
                    };
                    state.gateway_status = Some(gw);
                    state.push_feed(FeedKind::System, "GATEWAY", body);
                }
                Err(err) => state.push_feed(FeedKind::Error, "GATEWAY ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::SwitchSession(id) => {
            match client
                .attach_client(
                    &id,
                    &AttachClientRequest {
                        client_id: state.client_id.clone(),
                        surface: ViewMode::NativeTui,
                        attached_at_ms: now_ms(),
                        switch_view_mode: false,
                    },
                )
                .await
            {
                Ok(detail) => {
                    state.apply_session_detail(detail);
                    state.push_feed(FeedKind::System, "SWITCHED SESSION", id);
                    true
                }
                Err(err) => {
                    state.push_feed(FeedKind::Error, "SWITCH ERROR", err.to_string());
                    false
                }
            }
        }
        SlashCommand::LiveTurn(content) => {
            state.push_feed(FeedKind::User, "YOU (LIVE)", content.clone());
            let expanded = expand_at_file_refs(client, state, session_id, &content).await;
            let attachment_ids = state.take_staged_attachment_ids();
            state.is_turn_running = true;
            match client
                .submit_turn(
                    session_id,
                    &SubmitTurnRequest {
                        content: expanded,
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: false,
                        stream: true,
                        timestamp_ms: now_ms(),
                        max_tool_rounds: None,
                        attachment_ids,
                    },
                )
                .await
            {
                Ok(out) => {
                    state.is_turn_running = false;
                    let body = out.output_text.unwrap_or_default();
                    if !body.is_empty() {
                        state.status_line = format!("Live turn #{} completed", out.turn_index);
                    }
                }
                Err(err) => {
                    state.is_turn_running = false;
                    state.push_feed(FeedKind::Error, "LIVE ERROR", err.to_string());
                }
            }
            false
        }
        SlashCommand::NewSession(id) => {
            match client
                .create_session(&CreateSessionRequest {
                    session_id: id.clone(),
                    model_id: "unconfigured".to_string(),
                    provider_id: "axon-rs".to_string(),
                    timestamp_ms: now_ms(),
                })
                .await
            {
                Ok(_) => match client
                    .attach_client(
                        &id,
                        &AttachClientRequest {
                            client_id: state.client_id.clone(),
                            surface: ViewMode::NativeTui,
                            attached_at_ms: now_ms(),
                            switch_view_mode: true,
                        },
                    )
                    .await
                {
                    Ok(detail) => {
                        state.apply_session_detail(detail);
                        state.push_feed(FeedKind::System, "NEW SESSION", id);
                        true
                    }
                    Err(err) => {
                        state.push_feed(FeedKind::Error, "ATTACH ERROR", err.to_string());
                        false
                    }
                },
                Err(err) => {
                    state.push_feed(FeedKind::Error, "CREATE ERROR", err.to_string());
                    false
                }
            }
        }
        SlashCommand::SwitchMode(mode) => {
            match client.switch_view_mode(session_id, mode).await {
                Ok(sum) => {
                    state.active_session = Some(sum);
                    state.status_line = format!("Switched to {mode:?}");
                }
                Err(err) => state.push_feed(FeedKind::Error, "MODE ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::Audit => {
            match client.export_audit(session_id).await {
                Ok(audit) => state.push_feed(
                    FeedKind::System,
                    "AUDIT",
                    format!(
                        "records={} real={} mock={} sha={}",
                        audit.record_count,
                        audit.provenance_audit.real_provider.receipt_count,
                        audit.provenance_audit.simulated_mock.receipt_count,
                        audit
                            .export_sha256
                            .get(..12)
                            .unwrap_or(&audit.export_sha256)
                    ),
                ),
                Err(err) => state.push_feed(FeedKind::Error, "AUDIT ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::Compact(title) => {
            match client.compact_session(session_id, title, now_ms()).await {
                Ok(res) => {
                    let folded = res
                        .get("folded")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    let replaced = res
                        .get("replaced_count")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let fold_id = res
                        .get("fold_id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("-");
                    let shadow_ref = res
                        .get("shadow_ref")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("-");
                    let preview = res
                        .get("summary_preview")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let body = if folded {
                        if preview.is_empty() {
                            format!(
                                "folded=true replaced={replaced} fold_id={fold_id} shadow={shadow_ref}"
                            )
                        } else {
                            format!(
                                "folded=true replaced={replaced} fold_id={fold_id} shadow={shadow_ref} | {preview}"
                            )
                        }
                    } else if preview.is_empty() {
                        "folded=false (nothing to compact)".to_string()
                    } else {
                        format!("folded=false ({preview})")
                    };
                    state.push_feed(FeedKind::System, "COMPACT", body);
                }
                Err(err) => state.push_feed(FeedKind::Error, "COMPACT ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::CacheEconomics => {
            match client.cache_economics(session_id).await {
                Ok(val) => {
                    let real = val
                        .get("real_receipt_count")
                        .or_else(|| val.get("real_receipts"))
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let excluded = val
                        .get("excluded_non_real_count")
                        .or_else(|| val.get("excluded_non_real_receipts"))
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let hit_rate = val
                        .get("weighted_hit_rate")
                        .or_else(|| val.get("weighted_cache_hit_rate"))
                        .and_then(serde_json::Value::as_f64)
                        .map(|r| {
                            let pct = if r <= 1.0 { r * 100.0 } else { r };
                            format!("{pct:.1}%")
                        })
                        .unwrap_or_else(|| "n/a".to_string());
                    let payback = val
                        .get("payback_count")
                        .or_else(|| val.get("payback_events"))
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    state.push_feed(
                        FeedKind::System,
                        "CACHE ECONOMICS",
                        format!(
                            "real={real} excluded_non_real={excluded} weighted_hit_rate={hit_rate} payback={payback}"
                        ),
                    );
                }
                Err(err) => {
                    state.push_feed(FeedKind::Error, "CACHE ECONOMICS ERROR", err.to_string())
                }
            }
            false
        }
        SlashCommand::Rewind { target, preview } => {
            match client.list_checkpoints(session_id).await {
                Ok(checkpoints) => {
                    let Some(target_raw) = target else {
                        let body = if checkpoints.is_empty() {
                            "(no checkpoints recorded for this session)".to_string()
                        } else {
                            checkpoints
                                .iter()
                                .map(|cp| {
                                    format!(
                                        "{} | turn #{} | {} | files={}",
                                        cp.checkpoint_id,
                                        cp.turn_index,
                                        cp.label,
                                        cp.files.len()
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        state.push_feed(FeedKind::System, "CHECKPOINTS", body);
                        return false;
                    };

                    let resolved_id = if let Ok(turn_num) = target_raw.parse::<u64>() {
                        checkpoints
                            .iter()
                            .rev()
                            .find(|cp| cp.turn_index == turn_num)
                            .map(|cp| cp.checkpoint_id.clone())
                            .unwrap_or(target_raw)
                    } else {
                        target_raw
                    };

                    match client
                        .rewind_session(
                            session_id,
                            &RewindSessionRequest {
                                checkpoint_id: resolved_id,
                                preview,
                            },
                        )
                        .await
                    {
                        Ok(res) => {
                            let body = if let Some(prev) = res.restore_preview {
                                if prev.files.is_empty() {
                                    format!("preview {}: (no file changes)", prev.checkpoint_id)
                                } else {
                                    prev.files
                                        .iter()
                                        .map(|f| {
                                            format!(
                                                "[{}] {} ({})",
                                                f.action, f.rel_path, f.diff_summary
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                }
                            } else if let Some(rep) = res.restore_report {
                                format!(
                                    "restored={} deleted={} unchanged={}",
                                    rep.restored_files.len(),
                                    rep.deleted_files.len(),
                                    rep.unchanged_files.len()
                                )
                            } else {
                                format!(
                                    "checkpoint {} processed (preview={})",
                                    res.checkpoint_id, res.preview
                                )
                            };
                            let title = if res.preview {
                                format!("REWIND PREVIEW · {}", res.checkpoint_id)
                            } else {
                                format!("REWIND APPLIED · {}", res.checkpoint_id)
                            };
                            state.push_feed(FeedKind::System, title, body);
                        }
                        Err(err) => {
                            state.push_feed(FeedKind::Error, "REWIND ERROR", err.to_string())
                        }
                    }
                }
                Err(err) => state.push_feed(FeedKind::Error, "CHECKPOINTS ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::Fork(new_session_id) => {
            let target_turn = state.active_session.as_ref().map_or(0, |s| s.turn_count);
            match client
                .fork_session(
                    session_id,
                    &ForkSessionRequest {
                        target_turn,
                        new_session_id,
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(forked) => match client
                    .attach_client(
                        &forked.session_id,
                        &AttachClientRequest {
                            client_id: state.client_id.clone(),
                            surface: ViewMode::NativeTui,
                            attached_at_ms: now_ms(),
                            switch_view_mode: false,
                        },
                    )
                    .await
                {
                    Ok(detail) => {
                        state.apply_session_detail(detail);
                        state.sessions = client.list_sessions().await.unwrap_or_default();
                        state.push_feed(
                            FeedKind::System,
                            "FORKED SESSION",
                            format!(
                                "Forked {session_id} @ turn #{target_turn} -> {} (switched)",
                                forked.session_id
                            ),
                        );
                        true
                    }
                    Err(err) => {
                        state.push_feed(
                            FeedKind::System,
                            "FORKED SESSION",
                            format!(
                                "Forked {session_id} -> {} (attach failed: {err})",
                                forked.session_id
                            ),
                        );
                        false
                    }
                },
                Err(err) => {
                    state.push_feed(FeedKind::Error, "FORK ERROR", err.to_string());
                    false
                }
            }
        }
        SlashCommand::Usage => {
            match client.usage_calls(session_id).await {
                Ok(resp) => {
                    let bd = &resp.breakdown;
                    let mut lines = vec![format!(
                        "total={} (Real={} Mock={} Est={}) | in={} cached={} out={} reas={}",
                        bd.total_calls,
                        bd.real_billed_calls,
                        bd.simulated_calls,
                        bd.estimated_calls,
                        bd.total_input_tokens,
                        bd.total_cached_input_tokens,
                        bd.total_output_tokens,
                        bd.total_reasoning_tokens
                    )];
                    if let Some(hit) = bd.real_cache_hit_rate_pct.or(bd.overall_cache_hit_rate_pct)
                    {
                        lines.push(format!("cache_hit_rate={hit:.1}%"));
                    }
                    for m in &bd.by_model {
                        lines.push(format!(
                            "  model={} calls={} in={} cached={} out={} reas={}",
                            m.model_id,
                            m.calls,
                            m.input_tokens,
                            m.cached_input_tokens,
                            m.output_tokens,
                            m.reasoning_tokens
                        ));
                    }
                    for rec in resp.calls.iter().rev().take(8) {
                        lines.push(format!(
                            "  #{} {} [{}] in={:?} c={:?} out={:?} r={:?} {}ms",
                            rec.turn_index,
                            rec.model_id,
                            usage_provenance_badge(rec.provenance),
                            rec.input_tokens,
                            rec.cached_input_tokens,
                            rec.output_tokens,
                            rec.reasoning_tokens,
                            rec.latency_ms
                        ));
                    }
                    state.apply_usage_calls(resp);
                    state.push_feed(FeedKind::System, "USAGE CALLS", lines.join("\n"));
                }
                Err(err) => state.push_feed(FeedKind::Error, "USAGE ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::Attach(image_path) => {
            match prepare_image_attachment(Path::new(&image_path)) {
                Ok(req) => match client.upload_attachment(&req).await {
                    Ok(meta) => {
                        state.status_line =
                            format!("Staged attachment {} ({}B)", meta.filename, meta.byte_len);
                        state.push_feed(
                            FeedKind::System,
                            "ATTACHMENT STAGED",
                            format!(
                                "id={} file={} type={} bytes={} (will attach to next turn)",
                                meta.id, meta.filename, meta.media_type, meta.byte_len
                            ),
                        );
                        state.staged_attachments.push(meta);
                    }
                    Err(err) => {
                        state.push_feed(FeedKind::Error, "ATTACH UPLOAD ERROR", err.to_string())
                    }
                },
                Err(err) => state.push_feed(FeedKind::Error, "ATTACH ERROR", err),
            }
            false
        }
        SlashCommand::Model(model_id) => {
            let mut updated_notes = Vec::new();
            if let Ok(mut cfg_view) = client.get_config().await
                && let Some(gw_cfg) = cfg_view.config.gateway.as_mut()
            {
                gw_cfg.default_model = model_id.clone();
                match client.save_config(&cfg_view.config).await {
                    Ok(_) => updated_notes.push(format!("persisted config model={model_id}")),
                    Err(err) => {
                        state.push_feed(FeedKind::Error, "MODEL CONFIG ERROR", err.to_string());
                    }
                }
            }
            if let Ok(gw) = client.gateway_status().await
                && gw.configured
                && !gw.has_auth
                && let (Some(provider_id), Some(endpoint_url)) = (gw.provider_id, gw.endpoint_url)
            {
                let req = ConfigureGatewayRequest {
                    clear: false,
                    provider_id: Some(provider_id),
                    endpoint_url: Some(endpoint_url),
                    default_model: Some(model_id.clone()),
                    api_format: gw.api_format.unwrap_or(GatewayApiFormat::OpenaiCompat),
                    api_key: None,
                    api_key_env: None,
                    timeout_ms: None,
                    expected_provenance: gw.expected_provenance,
                    reasoning_effort: gw.reasoning_effort,
                    thinking_budget_tokens: gw.thinking_budget_tokens,
                };
                match client.configure_gateway(&req).await {
                    Ok(next_gw) => {
                        state.gateway_status = Some(next_gw);
                        updated_notes.push(format!("runtime gateway model={model_id}"));
                    }
                    Err(err) => {
                        state.push_feed(FeedKind::Error, "MODEL GATEWAY ERROR", err.to_string());
                    }
                }
            }
            if updated_notes.is_empty() {
                state.push_feed(
                    FeedKind::System,
                    "MODEL",
                    format!(
                        "No unauthenticated runtime gateway or persisted gateway config found to update to '{model_id}'. Configure gateway first or set api_key_env in config.json."
                    ),
                );
            } else {
                state.status_line = format!("Model -> {model_id}");
                state.push_feed(FeedKind::System, "MODEL UPDATED", updated_notes.join(" | "));
            }
            false
        }
        SlashCommand::SendTurn(content) => {
            state.push_feed(FeedKind::User, "YOU", content.clone());
            let expanded = expand_at_file_refs(client, state, session_id, &content).await;
            let attachment_ids = state.take_staged_attachment_ids();
            match client
                .submit_turn(
                    session_id,
                    &SubmitTurnRequest {
                        content: expanded,
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: true,
                        stream: false,
                        timestamp_ms: now_ms(),
                        max_tool_rounds: None,
                        attachment_ids,
                    },
                )
                .await
            {
                Ok(out) => {
                    let short_hash = out
                        .plan
                        .prefix_sha256
                        .get(..8)
                        .unwrap_or(&out.plan.prefix_sha256);
                    state.telemetry.prefix_bytes = out.plan.prefix_bytes;
                    let tip = if state.gateway_status.as_ref().is_none_or(|g| !g.configured) {
                        "\nTip: 未配置模型，运行 /setup 查看 30 秒连接指引（当前仅本地 Dry-Run 规划预览）。"
                    } else {
                        ""
                    };
                    state.push_feed(
                        FeedKind::Plan,
                        format!("DRY-RUN PLAN #{}", out.turn_index),
                        format!("prefix={short_hash} bytes={}{tip}", out.plan.prefix_bytes),
                    );
                }
                Err(err) => state.push_feed(FeedKind::Error, "TURN ERROR", err.to_string()),
            }
            false
        }
        _ => false,
    }
}
