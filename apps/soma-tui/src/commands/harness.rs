use axon_memory::{MemoryQuery, MemoryScope};
use axon_protocol::TrustTier;
use soma_core::WriteMemoryRequest;
use soma_tui::{
    AppState, BridgeHttpClient, FeedKind, KEYBOARD_SHORTCUTS_CHEATSHEET, SlashCommand,
    format_doctor_report_v3, format_setup_guide,
};

use crate::now_ms;

pub(super) async fn execute(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    cmd: SlashCommand,
) {
    match cmd {
        SlashCommand::Quit => {
            state.should_quit = true;
        }
        SlashCommand::Help => {
            state.push_feed(
                FeedKind::System,
                "COMMANDS",
                "/setup | /new <id> | /switch <id> | /fork <new_id> | /rewind [cp_id|turn] [--preview] | /mode <studio|geek|tui> | /perm <plan|safe|auto_edit|ask_all> | /panel <sessions|approvals|jobs|swarm|ext|usage> | /doctor | /keys | /usage | /skills | /rules | /bg [stop <proc_id>] | /attach <image_path> | /model <id> | !cmd | @file#L1-20 (Tab) | /live <msg> | /gateway | /tools | /ls [path] | /read <path> | /grep <q> | /approve [id] | /reject [id] | /ext [on|off|restart <id>] | /jobs | /swarm | /note <file>:<s[-e]> <txt> | /notes | /notes-clear | /feed-notes [instr] | /diff | /apply <wt> <files...> [--confirm] | /commit <msg> [--confirm] | /pr-draft [title] | /dispatch <prompt> | /engine | /mem <topic> <text> | /recall <q> | /audit | /compact [title] | /cache | /cancel | /quit",
            );
        }
        SlashCommand::Setup => {
            if let Ok(gw) = client.gateway_status().await {
                state.gateway_status = Some(gw);
            }
            if let Ok(st) = client.engine_status().await {
                state.engine_status = Some(st);
            }
            let guide =
                format_setup_guide(state.gateway_status.as_ref(), state.engine_status.as_ref());
            state.push_feed(FeedKind::System, "SETUP · 30 秒连接模型", guide);
        }
        SlashCommand::Keys => {
            state.push_feed(
                FeedKind::System,
                "KEYBOARD SHORTCUTS",
                KEYBOARD_SHORTCUTS_CHEATSHEET,
            );
        }
        SlashCommand::Doctor => {
            let health = client.health().await;
            let engine = client.engine_status().await;
            let gateway = client.gateway_status().await;
            let tools = client.tools_overview().await;
            let extensions = client.list_extensions().await;
            let config = client.get_config().await;
            let skills = client.list_skills().await;

            if let Ok(st) = &engine {
                state.engine_status = Some(st.clone());
            }
            if let Ok(gw) = &gateway {
                state.gateway_status = Some(gw.clone());
            }
            if let Ok(ov) = &extensions {
                state.apply_extensions_overview(ov.clone());
            }
            if let Ok(cfg) = &config {
                state.apply_config_view(cfg);
            }

            let h_err = health.as_ref().err().map(ToString::to_string);
            let e_err = engine.as_ref().err().map(ToString::to_string);
            let g_err = gateway.as_ref().err().map(ToString::to_string);
            let t_err = tools.as_ref().err().map(ToString::to_string);
            let x_err = extensions.as_ref().err().map(ToString::to_string);
            let c_err = config.as_ref().err().map(ToString::to_string);
            let s_err = skills.as_ref().err().map(ToString::to_string);

            let mut report = format_doctor_report_v3(
                health.as_ref().map_err(|_| h_err.as_deref().unwrap_or("")),
                engine.as_ref().map_err(|_| e_err.as_deref().unwrap_or("")),
                gateway.as_ref().map_err(|_| g_err.as_deref().unwrap_or("")),
                tools.as_ref().map_err(|_| t_err.as_deref().unwrap_or("")),
                extensions
                    .as_ref()
                    .map_err(|_| x_err.as_deref().unwrap_or("")),
                config.as_ref().map_err(|_| c_err.as_deref().unwrap_or("")),
                skills
                    .as_deref()
                    .map_err(|_| s_err.as_deref().unwrap_or("")),
            );
            report.push_str(&format!(
                "\nUsage:    Real={} | Mock={} (RealProviderReceipt vs SimulatedMockServer)",
                state.real_billed_receipts, state.simulated_receipts
            ));
            let is_degraded = state
                .sandbox_probe
                .as_ref()
                .is_some_and(|sp| sp.degraded_reason.is_some());
            if is_degraded {
                state.push_feed(FeedKind::Engine, "DOCTOR REPORT · SANDBOX DEGRADED", report);
            } else {
                state.push_feed(FeedKind::System, "DOCTOR REPORT", report);
            }
        }
        SlashCommand::ExtensionsList => match client.list_extensions().await {
            Ok(ov) => {
                let body = if ov.extensions.is_empty() {
                    "(no extensions installed)".to_string()
                } else {
                    ov.extensions
                        .iter()
                        .map(|e| {
                            let mcp_info = if e.mcp_servers_count > 0 {
                                let st = match e.mcp_runtime_status {
                                    Some(soma_core::McpRuntimeStatus::Running) => "running",
                                    Some(soma_core::McpRuntimeStatus::Degraded) => "degraded",
                                    Some(soma_core::McpRuntimeStatus::Stopped) | None => "stopped",
                                };
                                format!(" mcp={st}({} tools)", e.mcp_tools_count)
                            } else {
                                String::new()
                            };
                            format!(
                                "{} [{:?}]{mcp_info} v{}{}",
                                e.id,
                                e.health,
                                e.version,
                                e.diagnostic
                                    .as_deref()
                                    .map(|d| format!(" ({d})"))
                                    .unwrap_or_default()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let contract_ver = ov.contract_version;
                state.apply_extensions_overview(ov);
                state.push_feed(
                    FeedKind::System,
                    format!("EXTENSIONS · Contract v{contract_ver}"),
                    body,
                );
            }
            Err(err) => state.push_feed(FeedKind::Error, "EXT ERROR", err.to_string()),
        },
        SlashCommand::ExtensionToggle { id, enabled } => {
            match client
                .toggle_extension(
                    &id,
                    &soma_core::ToggleExtensionRequest {
                        enabled,
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(view) => state.push_feed(
                    FeedKind::System,
                    format!("EXT · {}", view.id),
                    format!(
                        "health={:?} enabled={} tools={}",
                        view.health, view.enabled, view.mcp_tools_count
                    ),
                ),
                Err(err) => state.push_feed(FeedKind::Error, "EXT ERROR", err.to_string()),
            }
        }
        SlashCommand::ExtensionRestart(id) => match client.restart_extension(&id).await {
            Ok(view) => state.push_feed(
                FeedKind::System,
                format!("EXT RESTART · {}", view.id),
                format!(
                    "health={:?} mcp={:?} tools={}",
                    view.health, view.mcp_runtime_status, view.mcp_tools_count
                ),
            ),
            Err(err) => state.push_feed(FeedKind::Error, "EXT ERROR", err.to_string()),
        },
        SlashCommand::WriteMemory { topic, content } => {
            let req = WriteMemoryRequest {
                entry_id: format!("mem-{}", now_ms()),
                topic,
                scope: MemoryScope::Project,
                content,
                source: "soma-tui".to_string(),
                session_id: Some(session_id.to_string()),
                recorded_at_ms: now_ms(),
                trust_tier: TrustTier::User,
                verified: true,
                tags: Vec::new(),
            };
            match client.write_memory(&req).await {
                Ok(entry) => state.push_feed(FeedKind::Memory, "MEMORY SAVED", entry.entry_id),
                Err(err) => state.push_feed(FeedKind::Error, "MEMORY ERROR", err.to_string()),
            }
        }
        SlashCommand::RecallMemory(query) => {
            let q = MemoryQuery {
                query,
                scope: None,
                tags: Vec::new(),
                min_trust: None,
                include_superseded: false,
                limit: 5,
                max_total_bytes: None,
            };
            match client.recall_memory(&q).await {
                Ok(hits) => {
                    let body = if hits.is_empty() {
                        "(no matches)".to_string()
                    } else {
                        hits.iter()
                            .map(|h| format!("[{}] {}", h.entry.topic, h.entry.content))
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    state.push_feed(FeedKind::Memory, "MEMORY RECALL", body);
                }
                Err(err) => state.push_feed(FeedKind::Error, "RECALL ERROR", err.to_string()),
            }
        }
        SlashCommand::Skills => match client.list_skills().await {
            Ok(skills) => {
                let body = if skills.is_empty() {
                    "(no SKILL.md skills discovered)".to_string()
                } else {
                    skills
                        .iter()
                        .map(|s| {
                            format!(
                                "{} [{}] — {} ({})",
                                s.name,
                                s.scope,
                                s.description,
                                s.path.display()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                state.push_feed(FeedKind::System, format!("SKILLS ({})", skills.len()), body);
            }
            Err(err) => state.push_feed(FeedKind::Error, "SKILLS ERROR", err.to_string()),
        },
        SlashCommand::Rules => match client.get_permission_rules().await {
            Ok(rules) => {
                let body = if rules.is_empty() {
                    "(no workspace permission rules configured)".to_string()
                } else {
                    [
                        format!("allow_tools: {:?}", rules.allow_tools),
                        format!("deny_tools: {:?}", rules.deny_tools),
                        format!("allow_command_prefixes: {:?}", rules.allow_command_prefixes),
                        format!("deny_command_prefixes: {:?}", rules.deny_command_prefixes),
                        format!("allow_write_globs: {:?}", rules.allow_write_globs),
                        format!("deny_write_globs: {:?}", rules.deny_write_globs),
                    ]
                    .join("\n")
                };
                state.push_feed(FeedKind::System, "PERMISSION RULES", body);
            }
            Err(err) => state.push_feed(FeedKind::Error, "RULES ERROR", err.to_string()),
        },
        SlashCommand::BgList => match client.list_bg_processes(session_id).await {
            Ok(procs) => {
                let body = if procs.is_empty() {
                    "(no background processes)".to_string()
                } else {
                    procs
                        .iter()
                        .map(|p| {
                            let status = if p.running {
                                "running".to_string()
                            } else {
                                format!("exited({:?})", p.exit_code)
                            };
                            format!(
                                "{} [{status}] pid={} sbox={} | {}",
                                p.proc_id, p.pid, p.sandbox_report.backend, p.command
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                state.background_processes = procs;
                state.push_feed(FeedKind::System, "BG PROCESSES", body);
            }
            Err(err) => state.push_feed(FeedKind::Error, "BG ERROR", err.to_string()),
        },
        SlashCommand::BgStop(proc_id) => match client.stop_bg_process(session_id, &proc_id).await {
            Ok(info) => {
                state.push_feed(
                    FeedKind::System,
                    "BG STOPPED",
                    format!(
                        "{} running={} exit={:?}",
                        info.proc_id, info.running, info.exit_code
                    ),
                );
            }
            Err(err) => state.push_feed(FeedKind::Error, "BG STOP ERROR", err.to_string()),
        },
        _ => {}
    }
}
