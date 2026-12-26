#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use axon_memory::{MemoryQuery, MemoryScope};
use axon_protocol::TrustTier;
use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::{CrosstermBackend, TestBackend};
use soma_core::{
    AttachClientRequest, AxonDispatchParams, AxonEngineConfig, BridgeConfig, BridgeEvent,
    BridgeServerConfig, BridgeServerHandle, ConfigureGatewayRequest, CreateSessionRequest,
    DEFAULT_AXON_ENGINE_URL, DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT, ForkSessionRequest,
    GatewayApiFormat, InvokeToolRequest, PermissionMode, ResolveApprovalRequest,
    RewindSessionRequest, SessionBridge, SubmitTurnRequest, ViewMode, WriteMemoryRequest,
    start_bridge_server,
};
use soma_tui::{
    AppState, BridgeHttpClient, FeedKind, MAX_AT_REF_BYTES, MAX_AT_REFS_PER_TURN, SidebarPanel,
    SlashCommand, extract_trailing_at_fragment, format_doctor_report_v3, format_setup_guide,
    parse_at_file_refs, parse_engine_jobs, prepare_image_attachment, render, truncate_utf8_bytes,
    usage_provenance_badge,
};
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(name = "soma-tui", about = "Axon Soma native pure-Rust terminal UI")]
struct Cli {
    #[arg(long, default_value_t = format!("http://{DEFAULT_BRIDGE_HOST}:{DEFAULT_BRIDGE_PORT}"))]
    bridge_url: String,
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    engine_url: String,
    #[arg(long, default_value = ".soma")]
    data_dir: PathBuf,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long, default_value = "default")]
    session: String,
    #[arg(long)]
    embedded: bool,
    #[arg(long)]
    check: bool,
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let (client, _embedded_guard) = init_bridge(&cli).await?;
    let mut state = AppState::new(client.base_url(), "soma-tui-local");

    bootstrap_session(&client, &mut state, &cli.session).await?;

    if cli.check {
        let report = run_headless_check(&client, &mut state, &cli.session).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    run_interactive_loop(&client, &mut state).await?;
    Ok(())
}

async fn init_bridge(
    cli: &Cli,
) -> Result<(BridgeHttpClient, Option<BridgeServerHandle>), Box<dyn std::error::Error>> {
    if cli.embedded {
        let data_dir = if cli.check {
            std::env::temp_dir().join(format!("axon-soma-tui-check-{}", now_ms()))
        } else {
            cli.data_dir.clone()
        };
        let bridge = SessionBridge::open(BridgeConfig {
            data_dir,
            workspace_root: cli.workspace.clone(),
            gateway: None,
            engine: Some(AxonEngineConfig {
                base_url: cli.engine_url.clone(),
                mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
                ..AxonEngineConfig::default()
            }),
            budget_limits: BudgetLimits::default(),
        })?
        .into_shared();
        let handle = start_bridge_server(
            bridge,
            BridgeServerConfig {
                host: DEFAULT_BRIDGE_HOST.to_string(),
                port: 0,
            },
        )
        .await?;
        let client = BridgeHttpClient::new(&handle.base_url())?;
        return Ok((client, Some(handle)));
    }
    let client = BridgeHttpClient::new(&cli.bridge_url)?;
    Ok((client, None))
}

async fn bootstrap_session(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let sessions = client.list_sessions().await.unwrap_or_default();
    if !sessions.iter().any(|s| s.session_id == session_id) {
        let _ = client
            .create_session(&CreateSessionRequest {
                session_id: session_id.to_string(),
                model_id: "unconfigured".to_string(),
                provider_id: "axon-rs".to_string(),
                timestamp_ms: now_ms(),
            })
            .await?;
    }
    let detail = client
        .attach_client(
            session_id,
            &AttachClientRequest {
                client_id: state.client_id.clone(),
                surface: ViewMode::NativeTui,
                attached_at_ms: now_ms(),
                switch_view_mode: true,
            },
        )
        .await?;
    state.apply_session_detail(detail);
    state.sessions = client.list_sessions().await.unwrap_or_default();
    state.engine_status = client.engine_status().await.ok();
    state.engine_jobs = client
        .engine_jobs()
        .await
        .ok()
        .map(|v| parse_engine_jobs(&v))
        .unwrap_or_default();
    state.gateway_status = client.gateway_status().await.ok();
    state.pending_approvals = client.list_approvals(session_id).await.unwrap_or_default();
    if let Ok(ov) = client.list_extensions().await {
        state.apply_extensions_overview(ov);
    }
    state.custom_commands = client.list_commands().await.unwrap_or_default();
    if let Ok(usage) = client.usage_calls(session_id).await {
        state.apply_usage_calls(usage);
    }
    if state.gateway_status.as_ref().is_none_or(|g| !g.configured) {
        let guide = format_setup_guide(state.gateway_status.as_ref(), state.engine_status.as_ref());
        state.push_feed(
            FeedKind::System,
            "FIRST-RUN SETUP · 首次使用引导 (/setup)",
            guide,
        );
    }
    Ok(())
}

async fn run_headless_check(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let switched = client
        .switch_view_mode(session_id, ViewMode::Studio)
        .await?;
    assert_eq!(switched.view_mode, ViewMode::Studio);
    let back = client
        .switch_view_mode(session_id, ViewMode::NativeTui)
        .await?;
    assert_eq!(back.view_mode, ViewMode::NativeTui);
    state.active_session = Some(back);
    state.telemetry.prefix_bytes = 8192;
    state.push_feed_with_diff(
        FeedKind::Plan,
        "CHECK DIFF SAMPLE",
        "Rendering side-by-side & unified diff paths",
        Some(
            "--- a/demo.rs\n+++ b/demo.rs\n@@ -1,2 +1,2 @@\n-let x = 1;\n+let x = 2;\n".to_string(),
        ),
    );

    let mut term_wide = Terminal::new(TestBackend::new(120, 36))?;
    term_wide.draw(|f| render(f, state))?;

    let mut term_narrow = Terminal::new(TestBackend::new(80, 24))?;
    term_narrow.draw(|f| render(f, state))?;

    let engine_online = state.engine_status.as_ref().is_some_and(|e| e.ok);

    Ok(serde_json::json!({
        "ok": true,
        "bridge_url": client.base_url(),
        "session_id": session_id,
        "view_mode_roundtrip": "native_tui -> studio -> native_tui",
        "rendered_frames": ["120x36", "80x24"],
        "engine_online": engine_online,
        "engine_pid": state.engine_status.as_ref().map(|e| e.pid),
        "free_writer_idle": state.engine_status.as_ref().map(|e| e.free_writer_idle),
    }))
}

async fn run_interactive_loop(
    client: &BridgeHttpClient,
    state: &mut AppState,
) -> Result<(), Box<dyn std::error::Error>> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let _guard = TerminalGuard;

    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<BridgeEvent>();
    let mut sse_task = state
        .active_session
        .as_ref()
        .map(|s| client.spawn_sse_listener(s.session_id.clone(), ev_tx.clone()));

    while !state.should_quit {
        while let Ok(ev) = ev_rx.try_recv() {
            handle_sse_event(state, ev);
        }
        if state.extensions_dirty
            && let Ok(ov) = client.list_extensions().await
        {
            state.apply_extensions_overview(ov);
        }
        terminal.draw(|f| render(f, state))?;

        if event::poll(Duration::from_millis(50))?
            && let Event::Key(key) = event::read()?
        {
            match (key.modifiers, key.code) {
                (KeyModifiers::CONTROL, KeyCode::Char('c')) => {
                    if state.is_turn_running {
                        let session_id = state
                            .active_session
                            .as_ref()
                            .map(|s| s.session_id.clone())
                            .unwrap_or_else(|| "default".to_string());
                        state.status_line = "Cancelling active turn...".to_string();
                        if let Err(err) = client.cancel_turn(&session_id).await {
                            state.push_feed(FeedKind::Error, "CANCEL ERROR", err.to_string());
                        }
                    } else {
                        state.should_quit = true;
                    }
                }
                (_, KeyCode::Esc) => {
                    state.should_quit = true;
                }
                (KeyModifiers::CONTROL, KeyCode::Char('b')) => {
                    state.show_sidebar = !state.show_sidebar;
                }
                (KeyModifiers::CONTROL, KeyCode::Char('t')) => {
                    let next = state.next_view_mode();
                    if let Some(id) = state.active_session.as_ref().map(|s| s.session_id.clone()) {
                        match client.switch_view_mode(&id, next).await {
                            Ok(sum) => {
                                state.active_session = Some(sum);
                                state.status_line = format!("Switched to {next:?}");
                            }
                            Err(err) => {
                                state.push_feed(FeedKind::Error, "MODE ERROR", err.to_string())
                            }
                        }
                    }
                }
                (KeyModifiers::ALT, KeyCode::Char('[')) => state.resize_sidebar(-2),
                (KeyModifiers::ALT, KeyCode::Char(']')) => state.resize_sidebar(2),
                (KeyModifiers::NONE, KeyCode::Char('[')) if state.input.is_empty() => {
                    state.resize_sidebar(-2)
                }
                (KeyModifiers::NONE, KeyCode::Char(']')) if state.input.is_empty() => {
                    state.resize_sidebar(2)
                }
                (KeyModifiers::ALT, KeyCode::Char('1')) => state.set_panel(SidebarPanel::Sessions),
                (KeyModifiers::ALT, KeyCode::Char('2')) => state.set_panel(SidebarPanel::Approvals),
                (KeyModifiers::ALT, KeyCode::Char('3')) => state.set_panel(SidebarPanel::Jobs),
                (KeyModifiers::ALT, KeyCode::Char('4')) => {
                    state.set_panel(SidebarPanel::Extensions);
                    if let Ok(ov) = client.list_extensions().await {
                        state.apply_extensions_overview(ov);
                    }
                }
                (KeyModifiers::ALT, KeyCode::Char('5')) => {
                    state.set_panel(SidebarPanel::Usage);
                    if let Some(id) = state.active_session.as_ref().map(|s| s.session_id.clone())
                        && let Ok(usage) = client.usage_calls(&id).await
                    {
                        state.apply_usage_calls(usage);
                    }
                }
                (_, KeyCode::Tab) => {
                    if extract_trailing_at_fragment(&state.input).is_some() {
                        if state.workspace_files_cache.is_none() {
                            refresh_workspace_files_cache(client, state).await;
                        }
                        let _ = state.complete_at_file();
                    }
                }
                (_, KeyCode::PageUp) => state.scroll = state.scroll.saturating_sub(5),
                (_, KeyCode::PageDown) => state.scroll = state.scroll.saturating_add(5),
                (_, KeyCode::Backspace) => state.handle_backspace(),
                (_, KeyCode::Enter) => {
                    let raw = state.take_input();
                    if let Some(perm_cmd) = parse_perm_command(&raw) {
                        execute_perm_command(client, state, perm_cmd).await;
                    } else if let Some(cmd) = SlashCommand::parse(&raw) {
                        let resolved_cmd = if matches!(cmd, SlashCommand::Help)
                            && !raw.trim().eq_ignore_ascii_case("/help")
                            && let Some((custom_name, expanded)) = state.expand_custom_slash(&raw)
                        {
                            state.push_feed(
                                FeedKind::System,
                                format!("CUSTOM COMMAND · /{custom_name}"),
                                expanded.clone(),
                            );
                            if state.gateway_status.as_ref().is_some_and(|g| g.configured) {
                                SlashCommand::LiveTurn(expanded)
                            } else {
                                SlashCommand::SendTurn(expanded)
                            }
                        } else {
                            cmd
                        };
                        let switched = execute_command(client, state, resolved_cmd).await;
                        if switched {
                            if let Some(old) = sse_task.take() {
                                old.abort();
                            }
                            sse_task = state.active_session.as_ref().map(|s| {
                                client.spawn_sse_listener(s.session_id.clone(), ev_tx.clone())
                            });
                        }
                    }
                }
                (_, KeyCode::Char(ch)) => state.handle_input_char(ch),
                _ => {}
            }
        }
    }

    if let Some(task) = sse_task {
        task.abort();
    }
    Ok(())
}

async fn refresh_workspace_files_cache(client: &BridgeHttpClient, state: &mut AppState) {
    let session_id = state
        .active_session
        .as_ref()
        .map(|s| s.session_id.clone())
        .unwrap_or_else(|| "default".to_string());
    if let Ok(res) = client
        .invoke_tool(
            &session_id,
            &InvokeToolRequest {
                tool_name: "list_files".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: now_ms(),
            },
        )
        .await
        && let Some(r) = res.result
        && r.ok
        && let Some(preview) = r.output.get("preview").and_then(serde_json::Value::as_str)
    {
        let files: Vec<String> = preview
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != "(empty)")
            .map(ToString::to_string)
            .collect();
        state.workspace_files_cache = Some(files);
    }
}

async fn expand_at_file_refs(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    content: &str,
) -> String {
    let refs = parse_at_file_refs(content);
    if refs.is_empty() {
        return content.to_string();
    }

    let mut sections = Vec::new();
    for file_ref in refs.iter().take(MAX_AT_REFS_PER_TURN) {
        let mut args = serde_json::json!({ "path": file_ref.path });
        if let Some(s) = file_ref.start_line {
            args["start_line"] = serde_json::json!(s);
        }
        if let Some(e) = file_ref.end_line {
            args["end_line"] = serde_json::json!(e);
        }
        match client
            .invoke_tool(
                session_id,
                &InvokeToolRequest {
                    tool_name: "read_file".to_string(),
                    arguments: args,
                    timestamp_ms: now_ms(),
                },
            )
            .await
        {
            Ok(res) if res.result.as_ref().is_some_and(|r| r.ok) => {
                let raw = res
                    .result
                    .as_ref()
                    .and_then(|r| r.output.get("preview"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let (snippet, truncated) = truncate_utf8_bytes(raw, MAX_AT_REF_BYTES);
                let note = if truncated {
                    " [truncated at 4 KiB]"
                } else {
                    ""
                };
                sections.push(format!("[ref {}{note}]\n{snippet}", file_ref.raw));
            }
            Ok(res) => {
                let err = res
                    .result
                    .and_then(|r| r.error)
                    .unwrap_or_else(|| "read_file failed".to_string());
                state.push_feed(FeedKind::Error, format!("REF {}", file_ref.raw), err);
            }
            Err(err) => {
                state.push_feed(
                    FeedKind::Error,
                    format!("REF {}", file_ref.raw),
                    err.to_string(),
                );
            }
        }
    }
    if refs.len() > MAX_AT_REFS_PER_TURN {
        let skipped = refs.len() - MAX_AT_REFS_PER_TURN;
        state.push_feed(
            FeedKind::System,
            "REF LIMIT",
            format!("Expanded first {MAX_AT_REFS_PER_TURN} @file refs ({skipped} skipped)."),
        );
    }

    if sections.is_empty() {
        content.to_string()
    } else {
        format!("{content}\n\n{}", sections.join("\n\n"))
    }
}

async fn execute_command(
    client: &BridgeHttpClient,
    state: &mut AppState,
    cmd: SlashCommand,
) -> bool {
    let session_id = state
        .active_session
        .as_ref()
        .map(|s| s.session_id.clone())
        .unwrap_or_else(|| "default".to_string());

    match cmd {
        SlashCommand::Quit => {
            state.should_quit = true;
            false
        }
        SlashCommand::Help => {
            state.push_feed(
                FeedKind::System,
                "COMMANDS",
                "/setup | /new <id> | /switch <id> | /fork <new_id> | /rewind [cp_id|turn] [--preview] | /mode <studio|geek|tui> | /perm <plan|safe|auto_edit|ask_all> | /panel <sessions|approvals|jobs|swarm|ext|usage> | /doctor | /usage | /skills | /rules | /bg [stop <proc_id>] | /attach <image_path> | /model <id> | !cmd | @file#L1-20 (Tab) | /live <msg> | /gateway | /tools | /ls [path] | /read <path> | /grep <q> | /approve [id] | /reject [id] | /ext [on|off|restart <id>] | /jobs | /swarm | /note <file>:<s[-e]> <txt> | /notes | /notes-clear | /feed-notes [instr] | /diff | /apply <wt> <files...> [--confirm] | /commit <msg> [--confirm] | /pr-draft [title] | /dispatch <prompt> | /engine | /mem <topic> <text> | /recall <q> | /audit | /compact [title] | /cache | /cancel | /quit",
            );
            false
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
            false
        }
        SlashCommand::Cancel => {
            match client.cancel_turn(&session_id).await {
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
                && let Ok(usage) = client.usage_calls(&session_id).await
            {
                state.apply_usage_calls(usage);
            }
            false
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

            let h_err = health.as_ref().err().map(ToString::to_string);
            let e_err = engine.as_ref().err().map(ToString::to_string);
            let g_err = gateway.as_ref().err().map(ToString::to_string);
            let t_err = tools.as_ref().err().map(ToString::to_string);
            let x_err = extensions.as_ref().err().map(ToString::to_string);
            let c_err = config.as_ref().err().map(ToString::to_string);
            let s_err = skills.as_ref().err().map(ToString::to_string);

            let report = format_doctor_report_v3(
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
            state.push_feed(FeedKind::System, "DOCTOR REPORT", report);
            false
        }
        SlashCommand::RunCommand(shell_cmd) => {
            match client
                .invoke_tool(
                    &session_id,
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
            false
        }
        SlashCommand::ToolsList => {
            match client.tools_overview().await {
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
            }
            false
        }
        SlashCommand::ListFiles(path) => {
            let args = match path {
                Some(p) => serde_json::json!({ "path": p }),
                None => serde_json::json!({}),
            };
            invoke_and_report(client, state, &session_id, "list_files", args).await;
            false
        }
        SlashCommand::ReadFile(path) => {
            invoke_and_report(
                client,
                state,
                &session_id,
                "read_file",
                serde_json::json!({ "path": path }),
            )
            .await;
            false
        }
        SlashCommand::SearchText(query) => {
            invoke_and_report(
                client,
                state,
                &session_id,
                "search_text",
                serde_json::json!({ "query": query }),
            )
            .await;
            false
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
                        &session_id,
                        &id,
                        &ResolveApprovalRequest {
                            approve: true,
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
            false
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
                        &session_id,
                        &id,
                        &ResolveApprovalRequest {
                            approve: false,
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
            false
        }
        SlashCommand::JobsRefresh => {
            match client.engine_jobs().await {
                Ok(val) => {
                    let jobs = parse_engine_jobs(&val);
                    let body = if jobs.is_empty() {
                        "(no jobs)".to_string()
                    } else {
                        jobs.iter()
                            .map(|j| format!("{} [{}] ({})", j.job_id, j.status, j.role))
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    state.engine_jobs = jobs;
                    state.push_feed(FeedKind::Engine, "4771 JOBS", body);
                }
                Err(err) => state.push_feed(FeedKind::Error, "JOBS ERROR", err.to_string()),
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
            let expanded = expand_at_file_refs(client, state, &session_id, &content).await;
            let attachment_ids = state.take_staged_attachment_ids();
            state.is_turn_running = true;
            match client
                .submit_turn(
                    &session_id,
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
        SlashCommand::EngineRefresh => {
            match client.engine_status().await {
                Ok(st) => {
                    state.push_feed(
                        FeedKind::Engine,
                        "ENGINE 4771",
                        format!(
                            "ok={} pid={} run={} queued={} free_wr={}",
                            st.ok, st.pid, st.running_jobs, st.queued_jobs, st.free_writer_idle
                        ),
                    );
                    state.engine_status = Some(st);
                }
                Err(err) => state.push_feed(FeedKind::Error, "ENGINE ERROR", err.to_string()),
            }
            if let Ok(val) = client.engine_jobs().await {
                state.engine_jobs = parse_engine_jobs(&val);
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
            match client.switch_view_mode(&session_id, mode).await {
                Ok(sum) => {
                    state.active_session = Some(sum);
                    state.status_line = format!("Switched to {mode:?}");
                }
                Err(err) => state.push_feed(FeedKind::Error, "MODE ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::Dispatch(prompt) => {
            let params = AxonDispatchParams {
                prompt,
                ..AxonDispatchParams::default()
            };
            match client.dispatch_to_engine(&session_id, &params).await {
                Ok(res) => state.push_feed(
                    FeedKind::Engine,
                    "DISPATCHED",
                    serde_json::to_string_pretty(&res).unwrap_or_default(),
                ),
                Err(err) => state.push_feed(FeedKind::Error, "DISPATCH ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::WriteMemory { topic, content } => {
            let req = WriteMemoryRequest {
                entry_id: format!("mem-{}", now_ms()),
                topic,
                scope: MemoryScope::Project,
                content,
                source: "soma-tui".to_string(),
                session_id: Some(session_id),
                recorded_at_ms: now_ms(),
                trust_tier: TrustTier::User,
                verified: true,
                tags: Vec::new(),
            };
            match client.write_memory(&req).await {
                Ok(entry) => state.push_feed(FeedKind::Memory, "MEMORY SAVED", entry.entry_id),
                Err(err) => state.push_feed(FeedKind::Error, "MEMORY ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::ExtensionsList => {
            match client.list_extensions().await {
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
                                        Some(soma_core::McpRuntimeStatus::Stopped) | None => {
                                            "stopped"
                                        }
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
            }
            false
        }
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
            false
        }
        SlashCommand::ExtensionRestart(id) => {
            match client.restart_extension(&id).await {
                Ok(view) => state.push_feed(
                    FeedKind::System,
                    format!("EXT RESTART · {}", view.id),
                    format!(
                        "health={:?} mcp={:?} tools={}",
                        view.health, view.mcp_runtime_status, view.mcp_tools_count
                    ),
                ),
                Err(err) => state.push_feed(FeedKind::Error, "EXT ERROR", err.to_string()),
            }
            false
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
            false
        }
        SlashCommand::Audit => {
            match client.export_audit(&session_id).await {
                Ok(audit) => state.push_feed(
                    FeedKind::System,
                    "AUDIT",
                    format!(
                        "records={} real={} sim={} sha={}",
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
            match client.compact_session(&session_id, title, now_ms()).await {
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
            match client.cache_economics(&session_id).await {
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
        SlashCommand::AddNote {
            file_path,
            start_line,
            end_line,
            comment,
        } => {
            match client
                .add_annotation(
                    &session_id,
                    &soma_core::AddDiffAnnotationRequest {
                        file_path,
                        start_line,
                        end_line: Some(end_line),
                        comment,
                        side: Some("new".to_string()),
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(ann) => {
                    state.staged_annotations.push(ann.clone());
                    state.push_feed(
                        FeedKind::System,
                        "ANNOTATION STAGED",
                        format!(
                            "{} ({}:L{}-L{})",
                            ann.id, ann.file_path, ann.start_line, ann.end_line
                        ),
                    );
                }
                Err(err) => state.push_feed(FeedKind::Error, "NOTE ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::ListNotes => {
            match client.list_annotations(&session_id).await {
                Ok(list) => {
                    let body = if list.is_empty() {
                        "(no staged annotations)".to_string()
                    } else {
                        list.iter()
                            .map(|a| {
                                format!(
                                    "{} {}:L{}-L{} {}",
                                    a.id, a.file_path, a.start_line, a.end_line, a.comment
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    state.staged_annotations = list;
                    state.push_feed(FeedKind::System, "STAGED NOTES", body);
                }
                Err(err) => state.push_feed(FeedKind::Error, "NOTES ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::ClearNotes => {
            match client.clear_annotations(&session_id).await {
                Ok(_) => {
                    state.staged_annotations.clear();
                    state.push_feed(FeedKind::System, "STAGED NOTES", "Cleared all annotations.");
                }
                Err(err) => state.push_feed(FeedKind::Error, "NOTES ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::FeedNotes(instruction) => {
            let dry_run = !state.gateway_status.as_ref().is_some_and(|g| g.configured);
            match client
                .feed_annotations(
                    &session_id,
                    &soma_core::FeedAnnotationsRequest {
                        instruction,
                        dry_run,
                        stream: !dry_run,
                        clear_after_feed: false,
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(res) => state.push_feed(
                    FeedKind::Plan,
                    format!("ANNOTATIONS FED ({})", res.annotation_count),
                    res.formatted_prompt,
                ),
                Err(err) => state.push_feed(FeedKind::Error, "FEED NOTES ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::WorkspaceDiff => {
            match client.workspace_diff().await {
                Ok(st) => state.push_feed_with_diff(
                    FeedKind::Plan,
                    format!("GIT DIFF · {} ({})", st.branch, st.head_sha),
                    format!("clean={} changed={}", st.clean, st.changed_files.len()),
                    if st.diff_text.is_empty() {
                        None
                    } else {
                        Some(st.diff_text)
                    },
                ),
                Err(err) => state.push_feed(FeedKind::Error, "DIFF ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::ApplyWorktree {
            worktree_path,
            owned_files,
            confirmed,
        } => {
            match client
                .workspace_apply(&soma_core::ApplyWorktreeRequest {
                    worktree_path,
                    owned_files,
                    confirmed,
                })
                .await
            {
                Ok(res) => state.push_feed_with_diff(
                    FeedKind::System,
                    format!("APPLY [{}]", res.status),
                    res.message,
                    res.diff_preview,
                ),
                Err(err) => state.push_feed(FeedKind::Error, "APPLY ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::Commit { message, confirmed } => {
            match client
                .workspace_commit(&soma_core::GitCommitRequest {
                    message,
                    files: Vec::new(),
                    confirmed,
                })
                .await
            {
                Ok(res) => state.push_feed(
                    FeedKind::System,
                    format!("COMMIT [{}]", res.status),
                    format!(
                        "{}{}",
                        res.message,
                        res.commit_sha
                            .map(|s| format!(" ({s})"))
                            .unwrap_or_default()
                    ),
                ),
                Err(err) => state.push_feed(FeedKind::Error, "COMMIT ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::PrDraft(title) => {
            match client
                .workspace_pr_draft(&soma_core::PrDraftRequest {
                    base_branch: None,
                    title,
                    confirmed: false,
                })
                .await
            {
                Ok(res) => state.push_feed(
                    FeedKind::Plan,
                    format!("PR DRAFT · {} (push=false)", res.title),
                    res.body_markdown,
                ),
                Err(err) => state.push_feed(FeedKind::Error, "PR DRAFT ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::SwarmRefresh => {
            match client.swarm_projection().await {
                Ok(sw) => {
                    state.push_feed(
                        FeedKind::Engine,
                        "SWARM PROJECTION",
                        format!(
                            "online={} run={} wr_idle={} ro_idle={} needs_human={} stopped={}",
                            sw.online,
                            sw.running_jobs,
                            sw.free_writer_idle,
                            sw.free_readonly_idle,
                            sw.needs_human_count,
                            sw.stopped_count
                        ),
                    );
                    state.swarm_projection = Some(sw);
                }
                Err(err) => state.push_feed(FeedKind::Error, "SWARM ERROR", err.to_string()),
            }
            false
        }
        SlashCommand::Rewind { target, preview } => {
            match client.list_checkpoints(&session_id).await {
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
                            &session_id,
                            &RewindSessionRequest {
                                checkpoint_id: resolved_id.clone(),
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
                    &session_id,
                    &ForkSessionRequest {
                        target_turn,
                        new_session_id: new_session_id.clone(),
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
            match client.usage_calls(&session_id).await {
                Ok(resp) => {
                    let bd = &resp.breakdown;
                    let mut lines = vec![format!(
                        "total={} (real={} sim={} est={}) | in={} cached={} out={} reas={}",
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
        SlashCommand::Skills => {
            match client.list_skills().await {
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
            }
            false
        }
        SlashCommand::Rules => {
            match client.get_permission_rules().await {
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
            }
            false
        }
        SlashCommand::BgList => {
            match client.list_bg_processes(&session_id).await {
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
            }
            false
        }
        SlashCommand::BgStop(proc_id) => {
            match client.stop_bg_process(&session_id, &proc_id).await {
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
            let expanded = expand_at_file_refs(client, state, &session_id, &content).await;
            let attachment_ids = state.take_staged_attachment_ids();
            match client
                .submit_turn(
                    &session_id,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum PermCommand {
    Show,
    Set(PermissionMode),
    Invalid(String),
}

fn parse_perm_command(input: &str) -> Option<PermCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (trimmed, ""),
    };
    if cmd != "/perm" {
        return None;
    }
    if rest.is_empty() {
        return Some(PermCommand::Show);
    }
    match PermissionMode::parse_str(rest) {
        Some(mode) => Some(PermCommand::Set(mode)),
        None => Some(PermCommand::Invalid(rest.to_string())),
    }
}

async fn execute_perm_command(client: &BridgeHttpClient, state: &mut AppState, cmd: PermCommand) {
    let session_id = state
        .active_session
        .as_ref()
        .map(|s| s.session_id.clone())
        .unwrap_or_else(|| "default".to_string());

    match cmd {
        PermCommand::Show => {
            let current = state
                .active_session
                .as_ref()
                .map(|s| s.permission_mode.as_str())
                .unwrap_or("unknown");
            state.push_feed(
                FeedKind::System,
                "PERMISSION MODE",
                format!("Current: {current} | Usage: /perm <plan|safe|auto_edit|ask_all>"),
            );
        }
        PermCommand::Set(mode) => match client.set_permission_mode(&session_id, mode).await {
            Ok(sum) => {
                let label = sum.permission_mode.as_str();
                state.active_session = Some(sum);
                state.status_line = format!("Permission -> {label}");
                state.push_feed(
                    FeedKind::System,
                    "PERMISSION MODE",
                    format!("Switched {session_id} to {label}"),
                );
            }
            Err(err) => state.push_feed(FeedKind::Error, "PERM ERROR", err.to_string()),
        },
        PermCommand::Invalid(raw) => {
            state.push_feed(
                FeedKind::Error,
                "PERM ERROR",
                format!(
                    "Unknown permission mode '{raw}'. Usage: /perm <plan|safe|auto_edit|ask_all>"
                ),
            );
        }
    }
}

fn handle_sse_event(state: &mut AppState, ev: BridgeEvent) {
    match ev {
        BridgeEvent::PermissionModeSwitched {
            session_id,
            permission_mode,
        } => {
            if let Some(active) = state
                .active_session
                .as_mut()
                .filter(|s| s.session_id == session_id)
            {
                active.permission_mode = permission_mode;
            }
            state.status_line = format!("Permission -> {}", permission_mode.as_str());
            state.push_feed(
                FeedKind::System,
                "PERMISSION MODE",
                format!("{session_id} switched to {}", permission_mode.as_str()),
            );
        }
        BridgeEvent::SubagentStatusUpdated {
            session_id,
            job_id,
            status,
            summary,
        } => {
            state.status_line = format!("Subagent {job_id}: {status}");
            let detail = match summary.as_deref() {
                Some(s) if !s.is_empty() => format!("{job_id} [{status}] ({session_id}): {s}"),
                _ => format!("{job_id} [{status}] ({session_id})"),
            };
            state.push_feed(FeedKind::Engine, "SUBAGENT", detail);
        }
        BridgeEvent::HookExecuted {
            session_id,
            extension_id,
            event,
            allowed,
            detail,
        } => {
            let verdict = if allowed { "allow" } else { "deny" };
            state.status_line = format!("Hook {extension_id} ({event:?}): {verdict}");
            let extra = detail
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!(" | {d}"))
                .unwrap_or_default();
            state.push_feed(
                if allowed {
                    FeedKind::System
                } else {
                    FeedKind::Error
                },
                format!("HOOK · {extension_id}"),
                format!("{event:?} {verdict} ({session_id}){extra}"),
            );
        }
        other => state.apply_bridge_event(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_perm_slash_command_variants() {
        assert_eq!(parse_perm_command("/perm"), Some(PermCommand::Show));
        assert_eq!(parse_perm_command("  /perm  "), Some(PermCommand::Show));
        assert_eq!(
            parse_perm_command("/perm plan"),
            Some(PermCommand::Set(PermissionMode::PlanOnly))
        );
        assert_eq!(
            parse_perm_command("/perm safe"),
            Some(PermCommand::Set(PermissionMode::SafeAuto))
        );
        assert_eq!(
            parse_perm_command("/perm auto_edit"),
            Some(PermCommand::Set(PermissionMode::AutoEdit))
        );
        assert_eq!(
            parse_perm_command("/perm ask_all"),
            Some(PermCommand::Set(PermissionMode::AskAll))
        );
        assert_eq!(
            parse_perm_command("/perm invalid_mode"),
            Some(PermCommand::Invalid("invalid_mode".to_string()))
        );
        assert_eq!(parse_perm_command("/help"), None);
        assert_eq!(parse_perm_command("plain text"), None);
    }
}
