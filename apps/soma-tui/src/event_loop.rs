use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use soma_core::BridgeEvent;
use soma_tui::{
    AppState, BridgeHttpClient, FeedKind, KEYBOARD_SHORTCUTS_CHEATSHEET, SidebarPanel,
    SlashCommand, extract_trailing_at_fragment, render,
};
use tokio::sync::mpsc;

use crate::commands::{
    execute_command, execute_perm_command, parse_perm_command, refresh_workspace_files_cache,
};

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub(crate) async fn run_interactive_loop(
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
                (KeyModifiers::NONE, KeyCode::Char('?')) if state.input.is_empty() => {
                    state.push_feed(
                        FeedKind::System,
                        "KEYBOARD SHORTCUTS",
                        KEYBOARD_SHORTCUTS_CHEATSHEET,
                    );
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
