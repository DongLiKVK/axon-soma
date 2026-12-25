#![forbid(unsafe_code)]

use std::io;
use std::path::PathBuf;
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
    BridgeServerConfig, BridgeServerHandle, CreateSessionRequest, DEFAULT_AXON_ENGINE_URL,
    DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT, InvokeToolRequest, ResolveApprovalRequest,
    SessionBridge, SubmitTurnRequest, ViewMode, WriteMemoryRequest, start_bridge_server,
};
use soma_tui::{AppState, BridgeHttpClient, FeedKind, SlashCommand, parse_engine_jobs, render};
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

    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|f| render(f, state))?;
    let engine_online = state.engine_status.as_ref().is_some_and(|e| e.ok);

    Ok(serde_json::json!({
        "ok": true,
        "bridge_url": client.base_url(),
        "session_id": session_id,
        "view_mode_roundtrip": "native_tui -> studio -> native_tui",
        "rendered_frame": "120x36",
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
            state.apply_bridge_event(ev);
        }
        terminal.draw(|f| render(f, state))?;

        if event::poll(Duration::from_millis(50))?
            && let Event::Key(key) = event::read()?
        {
            match (key.modifiers, key.code) {
                (KeyModifiers::CONTROL, KeyCode::Char('c')) | (_, KeyCode::Esc) => {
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
                (_, KeyCode::PageUp) => state.scroll = state.scroll.saturating_sub(5),
                (_, KeyCode::PageDown) => state.scroll = state.scroll.saturating_add(5),
                (_, KeyCode::Backspace) => state.handle_backspace(),
                (_, KeyCode::Enter) => {
                    let raw = state.take_input();
                    if let Some(cmd) = SlashCommand::parse(&raw) {
                        let switched = execute_command(client, state, cmd).await;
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
                "/new <id> | /switch <id> | /mode <studio|geek|tui> | /live <msg> | /gateway | /tools | /ls [path] | /read <path> | /grep <q> | /approve [id] | /reject [id] | /ext [on|off|restart <id>] | /jobs | /dispatch <prompt> | /engine | /mem <topic> <text> | /recall <q> | /audit | /quit",
            );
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
            match client
                .submit_turn(
                    &session_id,
                    &SubmitTurnRequest {
                        content,
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: false,
                        stream: true,
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(out) => {
                    let body = out.output_text.unwrap_or_default();
                    if !body.is_empty() {
                        state.status_line = format!("Live turn #{} completed", out.turn_index);
                    }
                }
                Err(err) => state.push_feed(FeedKind::Error, "LIVE ERROR", err.to_string()),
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
                    state.push_feed(
                        FeedKind::System,
                        format!("EXTENSIONS · Contract v{}", ov.contract_version),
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
        SlashCommand::SendTurn(content) => {
            state.push_feed(FeedKind::User, "YOU", content.clone());
            match client
                .submit_turn(
                    &session_id,
                    &SubmitTurnRequest {
                        content,
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: true,
                        stream: false,
                        timestamp_ms: now_ms(),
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
                    state.push_feed(
                        FeedKind::Plan,
                        format!("DRY-RUN PLAN #{}", out.turn_index),
                        format!("prefix={short_hash} bytes={}", out.plan.prefix_bytes),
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
                state.push_feed(
                    kind,
                    format!("TOOL · {tool_name}"),
                    if r.ok { text } else { r.error.unwrap_or(text) },
                );
            } else {
                state.push_feed(
                    FeedKind::Engine,
                    format!("APPROVAL REQUIRED · {tool_name}"),
                    res.unified_diff.unwrap_or(res.status),
                );
            }
        }
        Err(err) => state.push_feed(FeedKind::Error, "TOOL ERROR", err.to_string()),
    }
}
