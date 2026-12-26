use std::io;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::commands::{
    execute_command, execute_perm_command, expand_at_file_refs, parse_perm_command,
    refresh_workspace_files_cache,
};
use crate::runner::{attach_existing_session, now_ms};
use crate::{
    AppState, ApprovalKeyAction, BridgeHttpClient, CtrlCAction, EscAction, FeedKind,
    KEYBOARD_SHORTCUTS_CHEATSHEET, PlanReviewKeyAction, RewindPickerState, SidebarPanel,
    SlashCommand, render, route_approval_key, route_plan_review_key,
};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use soma_core::{
    ApprovalScope, BridgeEvent, ResolveApprovalRequest, ResolvePlanReviewRequest,
    RewindSessionRequest, SubmitTurnRequest,
};

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
    }
}

enum AsyncActionResult {
    LiveTurn {
        result: Result<(u64, Option<String>), String>,
    },
    Approval {
        approve: bool,
        result: Result<(String, Option<String>), String>,
    },
    PlanReview {
        approve: bool,
        result: Result<String, String>,
    },
}

pub(crate) async fn run_interactive_loop(
    client: &BridgeHttpClient,
    state: &mut AppState,
) -> Result<(), Box<dyn std::error::Error>> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    let _guard = TerminalGuard;

    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<BridgeEvent>();
    let (act_tx, mut act_rx) = mpsc::unbounded_channel::<AsyncActionResult>();
    let mut sse_task = state
        .active_session
        .as_ref()
        .map(|s| client.spawn_sse_listener(s.session_id.clone(), ev_tx.clone()));

    while !state.should_quit {
        while let Ok(ev) = ev_rx.try_recv() {
            handle_sse_event(state, ev);
        }
        while let Ok(done) = act_rx.try_recv() {
            handle_async_result(state, done);
        }
        if state.extensions_dirty
            && let Ok(ov) = client.list_extensions().await
        {
            state.apply_extensions_overview(ov);
        }
        terminal.draw(|f| render(f, state))?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        match event::read()? {
            Event::Paste(raw) => {
                state.composer.handle_paste(&raw);
                state.refresh_palette();
            }
            Event::Key(key) => {
                if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    continue;
                }
                if let Some(new_sess) =
                    handle_key_event(client, state, key.code, key.modifiers, &act_tx).await
                {
                    if let Some(old) = sse_task.take() {
                        old.abort();
                    }
                    sse_task = Some(client.spawn_sse_listener(new_sess, ev_tx.clone()));
                }
            }
            _ => {}
        }
    }

    if let Some(task) = sse_task {
        task.abort();
    }
    Ok(())
}

/// Processes one key event. Returns `Some(session_id)` when SSE listener must re-attach.
async fn handle_key_event(
    client: &BridgeHttpClient,
    state: &mut AppState,
    code: KeyCode,
    modifiers: KeyModifiers,
    act_tx: &mpsc::UnboundedSender<AsyncActionResult>,
) -> Option<String> {
    let active_session_id = state
        .active_session
        .as_ref()
        .map(|s| s.session_id.clone())
        .unwrap_or_else(|| "default".to_string());

    // 1. Interactive --resume session picker modal.
    if state.session_picker.is_some() {
        match (modifiers, code) {
            (_, KeyCode::Up) | (KeyModifiers::CONTROL, KeyCode::Char('p')) => {
                if let Some(p) = state.session_picker.as_mut() {
                    p.select_prev();
                }
            }
            (_, KeyCode::Down) | (KeyModifiers::CONTROL, KeyCode::Char('n')) => {
                if let Some(p) = state.session_picker.as_mut() {
                    p.select_next();
                }
            }
            (_, KeyCode::Enter) => {
                let target = state
                    .session_picker
                    .as_ref()
                    .and_then(|p| p.selected_entry().map(|e| e.session_id.clone()));
                if let Some(id) = target {
                    match attach_existing_session(client, state, &id, true).await {
                        Ok(()) => {
                            state.session_picker = None;
                            state.status_line = format!("Resumed {id}");
                            state.push_feed(
                                FeedKind::System,
                                "RESUMED SESSION",
                                format!("Attached to {id}"),
                            );
                            return Some(id);
                        }
                        Err(err) => {
                            state.push_feed(FeedKind::Error, "RESUME ERROR", err.to_string());
                        }
                    }
                }
            }
            (_, KeyCode::Esc) => {
                state.session_picker = None;
                if state.active_session.is_none() {
                    state.should_quit = true;
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('c')) => {
                state.should_quit = true;
            }
            _ => {}
        }
        return None;
    }

    // 2. Quick checkpoint rewind picker modal (double-Esc).
    if state.rewind_picker.is_some() {
        match (modifiers, code) {
            (_, KeyCode::Up) | (KeyModifiers::CONTROL, KeyCode::Char('p')) => {
                if let Some(p) = state.rewind_picker.as_mut() {
                    p.select_prev();
                }
            }
            (_, KeyCode::Down) | (KeyModifiers::CONTROL, KeyCode::Char('n')) => {
                if let Some(p) = state.rewind_picker.as_mut() {
                    p.select_next();
                }
            }
            (KeyModifiers::NONE, KeyCode::Char('p')) => {
                let cp_id = state
                    .rewind_picker
                    .as_ref()
                    .and_then(|p| p.selected_checkpoint().map(|c| c.checkpoint_id.clone()));
                if let Some(checkpoint_id) = cp_id {
                    run_rewind_action(client, state, &active_session_id, checkpoint_id, true).await;
                }
            }
            (_, KeyCode::Enter) => {
                let cp_id = state
                    .rewind_picker
                    .as_ref()
                    .and_then(|p| p.selected_checkpoint().map(|c| c.checkpoint_id.clone()));
                if let Some(checkpoint_id) = cp_id {
                    state.rewind_picker = None;
                    run_rewind_action(client, state, &active_session_id, checkpoint_id, false)
                        .await;
                }
            }
            (_, KeyCode::Esc) => {
                let _ = state.handle_esc(Instant::now());
            }
            _ => {}
        }
        return None;
    }

    // 3. Approval side-by-side diff modal.
    if state.approval_focus.diff_modal_open {
        match (modifiers, code) {
            (_, KeyCode::Up) => {
                state.approval_focus.diff_scroll =
                    state.approval_focus.diff_scroll.saturating_sub(1);
                return None;
            }
            (_, KeyCode::Down) => {
                state.approval_focus.diff_scroll =
                    state.approval_focus.diff_scroll.saturating_add(1);
                return None;
            }
            (_, KeyCode::PageUp) => {
                state.approval_focus.diff_scroll =
                    state.approval_focus.diff_scroll.saturating_sub(10);
                return None;
            }
            (_, KeyCode::PageDown) => {
                state.approval_focus.diff_scroll =
                    state.approval_focus.diff_scroll.saturating_add(10);
                return None;
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('v' | 'V'))
            | (_, KeyCode::Esc) => {
                state.approval_focus.diff_modal_open = false;
                return None;
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('y' | 'Y')) => {
                if let Some(appr) = state.focused_approval().cloned() {
                    state.approval_focus.diff_modal_open = false;
                    spawn_resolve_approval(
                        client.clone(),
                        active_session_id,
                        appr.approval_id,
                        true,
                        ApprovalScope::Once,
                        None,
                        None,
                        act_tx.clone(),
                    );
                }
                return None;
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('s' | 'S')) => {
                if let Some(appr) = state.focused_approval().cloned() {
                    state.approval_focus.diff_modal_open = false;
                    spawn_resolve_approval(
                        client.clone(),
                        active_session_id,
                        appr.approval_id,
                        true,
                        ApprovalScope::Session,
                        None,
                        None,
                        act_tx.clone(),
                    );
                }
                return None;
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('a' | 'A')) => {
                if let Some(appr) = state.focused_approval().cloned() {
                    state.approval_focus.diff_modal_open = false;
                    spawn_resolve_approval(
                        client.clone(),
                        active_session_id,
                        appr.approval_id,
                        true,
                        ApprovalScope::AlwaysRule,
                        None,
                        None,
                        act_tx.clone(),
                    );
                }
                return None;
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('n' | 'N')) => {
                if let Some(appr) = state.focused_approval().cloned() {
                    state.approval_focus.diff_modal_open = false;
                    spawn_resolve_approval(
                        client.clone(),
                        active_session_id,
                        appr.approval_id,
                        false,
                        ApprovalScope::Once,
                        Some("rejected in soma-tui".to_string()),
                        None,
                        act_tx.clone(),
                    );
                }
                return None;
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('e' | 'E')) => {
                if let Some(appr) = state.focused_approval().cloned() {
                    state.approval_focus.diff_modal_open = false;
                    state.approval_focus.reject_reason_for = Some(appr.approval_id);
                    state.composer.clear();
                    state.status_line = "Enter rejection feedback for model...".to_string();
                }
                return None;
            }
            _ => return None,
        }
    }

    // 4. Smart Esc state machine (never quits abruptly).
    if code == KeyCode::Esc {
        match state.handle_esc(Instant::now()) {
            EscAction::ClosedOverlay | EscAction::ClearedInput | EscAction::ArmedDoubleEsc => {}
            EscAction::CancelTurn => {
                if let Err(err) = client.cancel_turn(&active_session_id).await {
                    state.push_feed(FeedKind::Error, "CANCEL ERROR", err.to_string());
                }
            }
            EscAction::OpenRewindPicker => {
                match client.list_checkpoints(&active_session_id).await {
                    Ok(checkpoints) if !checkpoints.is_empty() => {
                        state.rewind_picker = Some(RewindPickerState::new(checkpoints));
                        state.status_line = "Select checkpoint to rewind".to_string();
                    }
                    Ok(_) => {
                        state.status_line = "No checkpoints recorded for this session".to_string();
                        state.push_feed(
                            FeedKind::System,
                            "CHECKPOINTS",
                            "(no checkpoints recorded for this session)",
                        );
                    }
                    Err(err) => {
                        state.push_feed(FeedKind::Error, "CHECKPOINTS ERROR", err.to_string());
                    }
                }
            }
        }
        return None;
    }

    // 5. Safe Ctrl+C state machine (cancel turn -> clear input -> double-press quit).
    if matches!(
        (modifiers, code),
        (KeyModifiers::CONTROL, KeyCode::Char('c'))
    ) {
        if state.handle_ctrl_c(Instant::now()) == CtrlCAction::CancelTurn
            && let Err(err) = client.cancel_turn(&active_session_id).await
        {
            state.push_feed(FeedKind::Error, "CANCEL ERROR", err.to_string());
        }
        return None;
    }

    // 6. Ctrl+D: quit only when composer is empty & idle without reject feedback.
    if matches!(
        (modifiers, code),
        (KeyModifiers::CONTROL, KeyCode::Char('d'))
    ) {
        if state.composer.is_empty()
            && state.approval_focus.reject_reason_for.is_none()
            && !state.has_blocking_overlay()
        {
            state.should_quit = true;
        } else {
            state.composer.delete_forward();
            state.refresh_palette();
        }
        return None;
    }

    // 7. Ctrl+O: expand/collapse latest streaming tool output card.
    if matches!(
        (modifiers, code),
        (KeyModifiers::CONTROL, KeyCode::Char('o'))
    ) {
        state.toggle_latest_tool_card_fold();
        return None;
    }

    // 8. Floating `/` or `@` completion palette navigation & accept.
    if state.palette.is_some() {
        match (modifiers, code) {
            (_, KeyCode::Up) => {
                if let Some(p) = state.palette.as_mut() {
                    p.select_prev();
                }
                return None;
            }
            (_, KeyCode::Down) => {
                if let Some(p) = state.palette.as_mut() {
                    p.select_next();
                }
                return None;
            }
            (KeyModifiers::NONE, KeyCode::Tab) => {
                if let Some(pal) = state.palette.take()
                    && let Some((replacement, _)) = pal.accept_text(false)
                {
                    state
                        .composer
                        .replace_range(pal.replace_start, pal.replace_end, &replacement);
                    state.refresh_palette();
                }
                return None;
            }
            (KeyModifiers::NONE, KeyCode::Enter) => {
                if let Some(pal) = state.palette.take()
                    && let Some((replacement, execute_now)) = pal.accept_text(true)
                {
                    state
                        .composer
                        .replace_range(pal.replace_start, pal.replace_end, &replacement);
                    if execute_now {
                        let raw = state.take_input();
                        return dispatch_submitted_input(client, state, raw, act_tx).await;
                    }
                    state.refresh_palette();
                }
                return None;
            }
            _ => {}
        }
    }

    // 9. Single-key inline approval bar (when pending approvals exist & composer is empty).
    if let Some(action) = route_approval_key(
        &state.pending_approvals,
        &state.approval_focus,
        state.composer.is_empty(),
        state.has_blocking_overlay(),
        code,
        modifiers,
    ) {
        match action {
            ApprovalKeyAction::ApproveOnce(id) => {
                state.status_line = format!("Approving {id} (once)...");
                spawn_resolve_approval(
                    client.clone(),
                    active_session_id,
                    id,
                    true,
                    ApprovalScope::Once,
                    None,
                    None,
                    act_tx.clone(),
                );
            }
            ApprovalKeyAction::ApproveSession(id) => {
                state.status_line = format!("Approving {id} (session)...");
                spawn_resolve_approval(
                    client.clone(),
                    active_session_id,
                    id,
                    true,
                    ApprovalScope::Session,
                    None,
                    None,
                    act_tx.clone(),
                );
            }
            ApprovalKeyAction::ApproveAlways(id) => {
                state.status_line = format!("Approving {id} (always)...");
                spawn_resolve_approval(
                    client.clone(),
                    active_session_id,
                    id,
                    true,
                    ApprovalScope::AlwaysRule,
                    None,
                    None,
                    act_tx.clone(),
                );
            }
            ApprovalKeyAction::Reject(id) => {
                state.status_line = format!("Rejecting {id}...");
                spawn_resolve_approval(
                    client.clone(),
                    active_session_id,
                    id,
                    false,
                    ApprovalScope::Once,
                    Some("rejected in soma-tui".to_string()),
                    None,
                    act_tx.clone(),
                );
            }
            ApprovalKeyAction::EnterRejectReason(id) => {
                state.approval_focus.reject_reason_for = Some(id);
                state.composer.clear();
                state.status_line = "Enter rejection feedback for model...".to_string();
            }
            ApprovalKeyAction::ToggleDiffView => {
                state.approval_focus.diff_modal_open = !state.approval_focus.diff_modal_open;
                state.approval_focus.diff_scroll = 0;
            }
            ApprovalKeyAction::CycleNext => {
                if !state.pending_approvals.is_empty() {
                    state.approval_focus.selected_idx =
                        (state.approval_focus.selected_idx + 1) % state.pending_approvals.len();
                }
            }
            ApprovalKeyAction::CyclePrev => {
                let len = state.pending_approvals.len();
                if len > 0 {
                    state.approval_focus.selected_idx = if state.approval_focus.selected_idx == 0 {
                        len - 1
                    } else {
                        state.approval_focus.selected_idx - 1
                    };
                }
            }
        }
        return None;
    }

    // 9b. Single-key inline Plan Review banner (only when no approvals/overlays block).
    if let Some(action) = route_plan_review_key(
        state.pending_plan_review.as_ref(),
        state.pending_approvals.is_empty(),
        state.composer.is_empty(),
        state.has_blocking_overlay(),
        code,
        modifiers,
    ) {
        match action {
            PlanReviewKeyAction::Approve(plan_id) => {
                state.status_line = format!("Approving plan {plan_id}...");
                spawn_resolve_plan_review(
                    client.clone(),
                    active_session_id,
                    true,
                    None,
                    act_tx.clone(),
                );
            }
            PlanReviewKeyAction::Reject(plan_id) => {
                state.status_line = format!("Rejecting plan {plan_id}...");
                spawn_resolve_plan_review(
                    client.clone(),
                    active_session_id,
                    false,
                    Some("rejected in soma-tui".to_string()),
                    act_tx.clone(),
                );
            }
        }
        return None;
    }

    // 10. Global layout / panel shortcuts & composer editing.
    match (modifiers, code) {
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
                    Err(err) => state.push_feed(FeedKind::Error, "MODE ERROR", err.to_string()),
                }
            }
        }
        (KeyModifiers::ALT, KeyCode::Char('[')) => state.resize_sidebar(-2),
        (KeyModifiers::ALT, KeyCode::Char(']')) => state.resize_sidebar(2),
        (KeyModifiers::NONE, KeyCode::Char('[')) if state.composer.is_empty() => {
            state.resize_sidebar(-2)
        }
        (KeyModifiers::NONE, KeyCode::Char(']')) if state.composer.is_empty() => {
            state.resize_sidebar(2)
        }
        (KeyModifiers::NONE, KeyCode::Char('?')) if state.composer.is_empty() => {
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
        (_, KeyCode::PageUp) => state.scroll = state.scroll.saturating_sub(5),
        (_, KeyCode::PageDown) => state.scroll = state.scroll.saturating_add(5),
        (KeyModifiers::SHIFT, KeyCode::Enter)
        | (KeyModifiers::ALT, KeyCode::Enter)
        | (KeyModifiers::CONTROL, KeyCode::Char('j')) => {
            state.composer.insert_newline();
            state.refresh_palette();
        }
        (_, KeyCode::Enter) => {
            if let Some(appr_id) = state.approval_focus.reject_reason_for.take() {
                let reason_raw = state.take_input();
                let reason = if reason_raw.trim().is_empty() {
                    "rejected in soma-tui".to_string()
                } else {
                    reason_raw.trim().to_string()
                };
                state.status_line = format!("Rejecting {appr_id} with feedback...");
                spawn_resolve_approval(
                    client.clone(),
                    active_session_id,
                    appr_id,
                    false,
                    ApprovalScope::Once,
                    Some(reason),
                    Some(true),
                    act_tx.clone(),
                );
                return None;
            }
            let raw = state.take_input();
            return dispatch_submitted_input(client, state, raw, act_tx).await;
        }
        (_, KeyCode::Tab) => {
            if crate::extract_trailing_at_fragment(state.composer.text()).is_some() {
                if state.workspace_files_cache.is_none() {
                    refresh_workspace_files_cache(client, state).await;
                }
                let _ = state.complete_at_file();
                state.refresh_palette();
            }
        }
        (_, KeyCode::Left) => {
            state.composer.move_left();
            state.refresh_palette();
        }
        (_, KeyCode::Right) => {
            state.composer.move_right();
            state.refresh_palette();
        }
        (_, KeyCode::Home) | (KeyModifiers::CONTROL, KeyCode::Char('a')) => {
            state.composer.move_home();
            state.refresh_palette();
        }
        (_, KeyCode::End) | (KeyModifiers::CONTROL, KeyCode::Char('e')) => {
            state.composer.move_end();
            state.refresh_palette();
        }
        (_, KeyCode::Up) => {
            let _ = state.composer.move_up();
            state.refresh_palette();
        }
        (_, KeyCode::Down) => {
            let _ = state.composer.move_down();
            state.refresh_palette();
        }
        (_, KeyCode::Backspace) => state.handle_backspace(),
        (_, KeyCode::Delete) => {
            state.composer.delete_forward();
            state.refresh_palette();
        }
        (KeyModifiers::CONTROL, KeyCode::Char('w')) => {
            state.composer.delete_prev_word();
            state.refresh_palette();
        }
        (KeyModifiers::CONTROL, KeyCode::Char('u')) => {
            state.composer.delete_to_line_start();
            state.refresh_palette();
        }
        (KeyModifiers::CONTROL, KeyCode::Char('k')) => {
            state.composer.delete_to_line_end();
            state.refresh_palette();
        }
        (modifiers, KeyCode::Char(ch))
            if !modifiers.contains(KeyModifiers::CONTROL)
                && !modifiers.contains(KeyModifiers::ALT) =>
        {
            state.handle_input_char(ch);
            if ch == '@' && state.workspace_files_cache.is_none() {
                refresh_workspace_files_cache(client, state).await;
                state.refresh_palette();
            }
        }
        _ => {}
    }

    None
}

async fn dispatch_submitted_input(
    client: &BridgeHttpClient,
    state: &mut AppState,
    raw: String,
    act_tx: &mpsc::UnboundedSender<AsyncActionResult>,
) -> Option<String> {
    if let Some(perm_cmd) = parse_perm_command(&raw) {
        execute_perm_command(client, state, perm_cmd).await;
        return None;
    }
    let cmd = SlashCommand::parse(&raw)?;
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

    // Run live turns asynchronously so streaming deltas and Esc cancel stay responsive.
    if let SlashCommand::LiveTurn(content) = resolved_cmd {
        if state.is_turn_running {
            state.status_line = "Turn already running — press Esc to cancel".to_string();
            return None;
        }
        let session_id = state
            .active_session
            .as_ref()
            .map(|s| s.session_id.clone())
            .unwrap_or_else(|| "default".to_string());
        state.push_feed(FeedKind::User, "YOU (LIVE)", content.clone());
        let expanded = expand_at_file_refs(client, state, &session_id, &content).await;
        let attachment_ids = state.take_staged_attachment_ids();
        state.is_turn_running = true;
        state.status_line = "Running live turn (Esc to cancel)...".to_string();
        let client_bg = client.clone();
        let tx = act_tx.clone();
        tokio::spawn(async move {
            let res = client_bg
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
                .map(|out| (out.turn_index, out.output_text))
                .map_err(|e| e.to_string());
            let _ = tx.send(AsyncActionResult::LiveTurn { result: res });
        });
        return None;
    }

    let switched = execute_command(client, state, resolved_cmd).await;
    if switched {
        state.active_session.as_ref().map(|s| s.session_id.clone())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_resolve_approval(
    client: BridgeHttpClient,
    session_id: String,
    approval_id: String,
    approve: bool,
    scope: ApprovalScope,
    reason: Option<String>,
    continue_turn: Option<bool>,
    tx: mpsc::UnboundedSender<AsyncActionResult>,
) {
    tokio::spawn(async move {
        let res = client
            .resolve_approval(
                &session_id,
                &approval_id,
                &ResolveApprovalRequest {
                    approve,
                    scope,
                    reason,
                    continue_turn,
                    timestamp_ms: now_ms(),
                },
            )
            .await
            .map(|r| {
                let cont = r.continuation.and_then(|c| c.output_text);
                (r.status, cont)
            })
            .map_err(|e| e.to_string());
        let _ = tx.send(AsyncActionResult::Approval {
            approve,
            result: res,
        });
    });
}

fn spawn_resolve_plan_review(
    client: BridgeHttpClient,
    session_id: String,
    approve: bool,
    feedback: Option<String>,
    tx: mpsc::UnboundedSender<AsyncActionResult>,
) {
    tokio::spawn(async move {
        let res = client
            .resolve_plan_review(
                &session_id,
                &ResolvePlanReviewRequest {
                    approve,
                    feedback,
                    switch_to_mode: None,
                    timestamp_ms: now_ms(),
                },
            )
            .await
            .map(|p| format!("{} ({:?})", p.title, p.status))
            .map_err(|e| e.to_string());
        let _ = tx.send(AsyncActionResult::PlanReview {
            approve,
            result: res,
        });
    });
}

async fn run_rewind_action(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    checkpoint_id: String,
    preview: bool,
) {
    match client
        .rewind_session(
            session_id,
            &RewindSessionRequest {
                checkpoint_id,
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
                        .map(|f| format!("[{}] {} ({})", f.action, f.rel_path, f.diff_summary))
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
            state.status_line = title.clone();
            state.push_feed(FeedKind::System, title, body);
        }
        Err(err) => state.push_feed(FeedKind::Error, "REWIND ERROR", err.to_string()),
    }
}

fn handle_async_result(state: &mut AppState, done: AsyncActionResult) {
    match done {
        AsyncActionResult::LiveTurn { result } => {
            state.is_turn_running = false;
            match result {
                Ok((turn_idx, Some(text))) if !text.is_empty() => {
                    state.status_line = format!("Live turn #{turn_idx} completed");
                }
                Ok(_) => {
                    state.status_line = "Ready".to_string();
                }
                Err(err) => {
                    state.push_feed(FeedKind::Error, "LIVE ERROR", err);
                }
            }
        }
        AsyncActionResult::Approval { approve, result } => {
            let heading = if approve { "APPROVED" } else { "REJECTED" };
            let err_head = if approve {
                "APPROVE ERROR"
            } else {
                "REJECT ERROR"
            };
            match result {
                Ok((status, Some(cont))) if !cont.is_empty() => {
                    state.status_line = format!("{heading}: {status}");
                    state.push_feed(
                        FeedKind::System,
                        heading,
                        format!("{status} | next: {cont}"),
                    );
                }
                Ok((status, _)) => {
                    state.status_line = format!("{heading}: {status}");
                    state.push_feed(FeedKind::System, heading, status);
                }
                Err(err) => {
                    state.push_feed(FeedKind::Error, err_head, err);
                }
            }
        }
        AsyncActionResult::PlanReview { approve, result } => {
            let heading = if approve {
                "PLAN APPROVED"
            } else {
                "PLAN REJECTED"
            };
            match result {
                Ok(detail) => {
                    state.status_line = format!("{heading}: {detail}");
                    state.push_feed(FeedKind::Plan, heading, detail);
                }
                Err(err) => {
                    state.push_feed(FeedKind::Error, "PLAN REVIEW ERROR", err);
                }
            }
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
