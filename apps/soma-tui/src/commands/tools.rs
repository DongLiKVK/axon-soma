use crate::runner::now_ms;
use crate::{AppState, BridgeHttpClient, FeedKind, SlashCommand};
use soma_core::{ApprovalScope, InvokeToolRequest, ResolveApprovalRequest};

pub(super) async fn execute(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    cmd: SlashCommand,
) {
    match cmd {
        SlashCommand::RunCommand(shell_cmd) => {
            match client
                .invoke_tool(
                    session_id,
                    &InvokeToolRequest {
                        tool_name: "run_command".to_string(),
                        arguments: serde_json::json!({ "command": shell_cmd }),
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(res) => {
                    if let Some(approval) = res.approval {
                        let id = approval.approval_id.clone();
                        let diff = approval.unified_diff.clone().or(res.unified_diff);
                        state.upsert_pending_approval(approval);
                        state.push_feed_with_diff(
                            FeedKind::Engine,
                            "COMMAND APPROVAL REQUIRED",
                            format!(
                                "Queued '{shell_cmd}' (id={id}). Run /approve {id} to execute or /reject {id} to cancel."
                            ),
                            diff,
                        );
                    } else if let Some(r) = res.result {
                        let text = r
                            .output
                            .get("preview")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        state.push_feed_with_diff(
                            if r.ok {
                                FeedKind::Assistant
                            } else {
                                FeedKind::Error
                            },
                            "COMMAND RESULT",
                            if r.ok { text } else { r.error.unwrap_or(text) },
                            res.unified_diff,
                        );
                    }
                }
                Err(err) => state.push_feed(FeedKind::Error, "COMMAND ERROR", err.to_string()),
            }
        }
        SlashCommand::ToolsList => match client.tools_overview().await {
            Ok(ov) => {
                let body = ov
                    .tools
                    .iter()
                    .map(|t| {
                        let tag = if t.name.starts_with("ext.") {
                            " [mcp]"
                        } else {
                            ""
                        };
                        format!("{}{tag} ({:?}): {}", t.name, t.access_mode, t.summary)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                state.push_feed(
                    FeedKind::System,
                    format!("TOOLS · {}", ov.workspace_root),
                    body,
                );
            }
            Err(err) => state.push_feed(FeedKind::Error, "TOOLS ERROR", err.to_string()),
        },
        SlashCommand::ListFiles(path) => {
            let args = match path {
                Some(p) => serde_json::json!({ "path": p }),
                None => serde_json::json!({}),
            };
            invoke_and_report(client, state, session_id, "list_files", args).await;
        }
        SlashCommand::ReadFile(path) => {
            invoke_and_report(
                client,
                state,
                session_id,
                "read_file",
                serde_json::json!({ "path": path }),
            )
            .await;
        }
        SlashCommand::SearchText(query) => {
            invoke_and_report(
                client,
                state,
                session_id,
                "search_text",
                serde_json::json!({ "query": query }),
            )
            .await;
        }
        SlashCommand::Approve(opt_id) => {
            let target_id = opt_id.or_else(|| {
                state
                    .pending_approvals
                    .first()
                    .map(|a| a.approval_id.clone())
            });
            match target_id {
                Some(id) => match client
                    .resolve_approval(
                        session_id,
                        &id,
                        &ResolveApprovalRequest {
                            approve: true,
                            scope: ApprovalScope::Once,
                            reason: None,
                            continue_turn: None,
                            timestamp_ms: now_ms(),
                        },
                    )
                    .await
                {
                    Ok(res) => {
                        let detail = match res
                            .continuation
                            .as_ref()
                            .and_then(|c| c.output_text.as_deref())
                        {
                            Some(text) if !text.is_empty() => {
                                format!("{} | next: {text}", res.status)
                            }
                            _ => res.status,
                        };
                        state.push_feed(FeedKind::System, "APPROVED", detail);
                    }
                    Err(err) => state.push_feed(FeedKind::Error, "APPROVE ERROR", err.to_string()),
                },
                None => state.push_feed(FeedKind::System, "APPROVALS", "No pending approvals."),
            }
        }
        SlashCommand::Reject(opt_id) => {
            let target_id = opt_id.or_else(|| {
                state
                    .pending_approvals
                    .first()
                    .map(|a| a.approval_id.clone())
            });
            match target_id {
                Some(id) => match client
                    .resolve_approval(
                        session_id,
                        &id,
                        &ResolveApprovalRequest {
                            approve: false,
                            scope: ApprovalScope::Once,
                            reason: Some("rejected in soma-tui".to_string()),
                            continue_turn: None,
                            timestamp_ms: now_ms(),
                        },
                    )
                    .await
                {
                    Ok(res) => state.push_feed(FeedKind::System, "REJECTED", res.status),
                    Err(err) => state.push_feed(FeedKind::Error, "REJECT ERROR", err.to_string()),
                },
                None => state.push_feed(FeedKind::System, "APPROVALS", "No pending approvals."),
            }
        }
        _ => {}
    }
}

async fn invoke_and_report(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) {
    match client
        .invoke_tool(
            session_id,
            &InvokeToolRequest {
                tool_name: tool_name.to_string(),
                arguments,
                timestamp_ms: now_ms(),
            },
        )
        .await
    {
        Ok(res) => {
            if let Some(r) = res.result {
                let text = r
                    .output
                    .get("preview")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let kind = if r.ok {
                    FeedKind::Assistant
                } else {
                    FeedKind::Error
                };
                state.push_feed_with_diff(
                    kind,
                    format!("TOOL · {tool_name}"),
                    if r.ok { text } else { r.error.unwrap_or(text) },
                    res.unified_diff,
                );
            } else {
                if let Some(appr) = res.approval {
                    state.upsert_pending_approval(appr);
                }
                state.push_feed_with_diff(
                    FeedKind::Engine,
                    format!("APPROVAL REQUIRED · {tool_name}"),
                    "Pending user confirmation. Run /approve or /reject.",
                    res.unified_diff,
                );
            }
        }
        Err(err) => state.push_feed(FeedKind::Error, "TOOL ERROR", err.to_string()),
    }
}
