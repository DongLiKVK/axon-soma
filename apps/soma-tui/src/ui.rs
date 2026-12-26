use axon_protocol::UsageProvenance;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use soma_core::{ExtensionHealth, McpRuntimeStatus, PlanReviewStatus};

use crate::{
    AppState, FeedKind, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, PaletteMode, SidebarPanel,
    TOOL_COLLAPSED_TAIL_LINES, ToolCardMeta, ToolCardStatus, render_diff_lines_with_annotations,
    usage_provenance_badge, view_mode_label,
};

const ACCENT: Color = Color::Cyan;
const OK: Color = Color::Green;
const WARN: Color = Color::Yellow;
const ERR: Color = Color::Red;
const MUTED: Color = Color::DarkGray;
const FG: Color = Color::White;

/// Renders the complete **Axon Soma** terminal UI into `frame`.
pub fn render(frame: &mut Frame, state: &AppState) {
    let show_approval_bar = !state.pending_approvals.is_empty()
        && state.session_picker.is_none()
        && state.rewind_picker.is_none()
        && !state.approval_focus.diff_modal_open;
    let show_plan_banner = !show_approval_bar
        && state
            .pending_plan_review
            .as_ref()
            .is_some_and(|p| p.status == PlanReviewStatus::Pending)
        && state.session_picker.is_none()
        && state.rewind_picker.is_none()
        && !state.approval_focus.diff_modal_open;
    let banner_h = if show_approval_bar || show_plan_banner {
        3
    } else {
        0
    };
    let input_visible_lines = state.composer.line_count().clamp(1, 6) as u16;
    let input_box_h = input_visible_lines + 2;
    let footer_h = banner_h + input_box_h + 1;

    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
            Constraint::Length(footer_h),
        ])
        .split(frame.area());

    render_header(frame, outer[0], state);
    render_body(frame, outer[1], frame.area().width, state);
    render_telemetry_bar(frame, outer[2], state);
    render_footer(
        frame,
        outer[3],
        state,
        show_approval_bar,
        show_plan_banner,
        input_visible_lines,
    );

    if state.palette.is_some()
        && state.session_picker.is_none()
        && state.rewind_picker.is_none()
        && !state.approval_focus.diff_modal_open
    {
        render_palette_overlay(frame, outer[3], state);
    }
    if state.approval_focus.diff_modal_open {
        render_approval_diff_modal(frame, frame.area(), state);
    }
    if state.rewind_picker.is_some() {
        render_rewind_picker_modal(frame, frame.area(), state);
    }
    if state.session_picker.is_some() {
        render_session_picker_modal(frame, frame.area(), state);
    }
}

fn render_header(frame: &mut Frame, area: Rect, state: &AppState) {
    let (sess_id, mode_txt, view_txt, wm_txt) = match &state.active_session {
        Some(s) => {
            let wm = match &s.confirmed_watermark {
                Some(w) => {
                    let prefix = w.prefix_sha256.get(..8).unwrap_or(&w.prefix_sha256);
                    format!("WM#{}:{}", w.turn_index, prefix)
                }
                None => "WM:none".to_string(),
            };
            (
                s.session_id.as_str(),
                format!("{:?}", s.mode),
                view_mode_label(s.view_mode),
                wm,
            )
        }
        None => (
            "none",
            "ColdStart".to_string(),
            "NATIVE-TUI",
            "WM:none".to_string(),
        ),
    };

    let (eng_label, eng_color) = match &state.engine_status {
        Some(st) if st.ok => (
            format!("4771 ONLINE · {} free", st.healthy_free_writer_idle),
            OK,
        ),
        Some(_) => ("STANDALONE".to_string(), WARN),
        None => ("STANDALONE".to_string(), MUTED),
    };

    let (gw_label, gw_color) = match &state.gateway_status {
        Some(gw) if gw.configured => ("GW: live", OK),
        _ => ("GW: /setup", MUTED),
    };

    let mut spans = vec![
        Span::styled(
            " AXON SOMA ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            sess_id,
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" ({mode_txt})"), Style::default().fg(MUTED)),
        Span::raw("  │  "),
        Span::styled(
            view_txt,
            Style::default().fg(WARN).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  │  "),
        Span::styled(eng_label, Style::default().fg(eng_color)),
        Span::raw("  │  "),
        Span::styled(gw_label, Style::default().fg(gw_color)),
        Span::raw("  │  "),
        Span::styled(wm_txt, Style::default().fg(ACCENT)),
    ];
    if !state.pending_approvals.is_empty() {
        spans.push(Span::raw("  │  "));
        spans.push(Span::styled(
            format!("PEND: {}", state.pending_approvals.len()),
            Style::default()
                .fg(Color::Black)
                .bg(WARN)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !state.staged_attachments.is_empty() {
        spans.push(Span::raw("  │  "));
        spans.push(Span::styled(
            format!("ATT: {}", state.staged_attachments.len()),
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(sp) = &state.sandbox_probe {
        spans.push(Span::raw("  │  "));
        let label = soma_core::sandbox::sandbox_badge_label(sp.active, sp, true);
        if sp.is_kernel_enforced() {
            spans.push(Span::styled(
                format!(" {label} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(OK)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if label == "FAIL-CLOSED" {
            spans.push(Span::styled(
                format!(" {label} "),
                Style::default()
                    .fg(Color::White)
                    .bg(ERR)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if sp.degraded_reason.is_some() {
            spans.push(Span::styled(
                format!(" {label} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(WARN)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                format!("SBOX:{}", sp.active.as_str()),
                Style::default().fg(MUTED),
            ));
        }
    }
    spans.push(Span::raw("  │  "));
    spans.push(Span::styled(
        format!("Real:{}", state.real_billed_receipts),
        Style::default().fg(if state.real_billed_receipts > 0 {
            OK
        } else {
            MUTED
        }),
    ));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(
        format!("Mock:{}", state.simulated_receipts),
        Style::default().fg(if state.simulated_receipts > 0 {
            WARN
        } else {
            MUTED
        }),
    ));

    let header = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(header, area);
}

fn render_body(frame: &mut Frame, area: Rect, terminal_width: u16, state: &AppState) {
    if state.show_sidebar && area.width >= 68 {
        let max_safe = area.width.saturating_sub(36).max(MIN_SIDEBAR_WIDTH);
        let panel_w = state
            .sidebar_width
            .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
            .min(max_safe);
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(36), Constraint::Length(panel_w)])
            .split(area);
        render_feed(frame, split[0], terminal_width, state);
        render_right_panel(frame, split[1], state);
    } else {
        render_feed(frame, area, terminal_width, state);
    }
}

fn render_right_panel(frame: &mut Frame, area: Rect, state: &AppState) {
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(4)])
        .split(area);

    let tabs = [
        (SidebarPanel::Sessions, "1:Sess"),
        (SidebarPanel::Approvals, "2:Appr"),
        (SidebarPanel::Jobs, "3:Jobs"),
        (SidebarPanel::Extensions, "4:Ext"),
        (SidebarPanel::Usage, "5:Use"),
    ];
    let mut tab_spans = Vec::with_capacity(tabs.len() * 2);
    for (idx, (panel, label)) in tabs.iter().enumerate() {
        if idx > 0 {
            tab_spans.push(Span::raw(" "));
        }
        let style = if *panel == state.active_panel {
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        tab_spans.push(Span::styled(*label, style));
    }
    frame.render_widget(Paragraph::new(Line::from(tab_spans)), layout[0]);

    match state.active_panel {
        SidebarPanel::Sessions => render_sessions_panel(frame, layout[1], state),
        SidebarPanel::Approvals => render_approvals_panel(frame, layout[1], state),
        SidebarPanel::Jobs => render_jobs_panel(frame, layout[1], state),
        SidebarPanel::Extensions => render_extensions_panel(frame, layout[1], state),
        SidebarPanel::Usage => render_usage_panel(frame, layout[1], state),
    }
}

fn render_sessions_panel(frame: &mut Frame, area: Rect, state: &AppState) {
    let show_compact_jobs = !state.engine_jobs.is_empty() && area.height >= 14;
    let chunks = if show_compact_jobs {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(4),
                Constraint::Length(5),
                Constraint::Length(6),
            ])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(4), Constraint::Length(5)])
            .split(area)
    };

    let active_id = state.active_session.as_ref().map(|s| s.session_id.as_str());
    let session_items: Vec<ListItem> = if state.sessions.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no sessions)",
            Style::default().fg(MUTED),
        ))]
    } else {
        state
            .sessions
            .iter()
            .map(|s| {
                let is_active = Some(s.session_id.as_str()) == active_id;
                let marker = if is_active { "▸ " } else { "  " };
                let style = if is_active {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(FG)
                };
                ListItem::new(Line::styled(format!("{marker}{}", s.session_id), style))
            })
            .collect()
    };
    let sessions_list = List::new(session_items).block(
        Block::default()
            .title(" Sessions ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(sessions_list, chunks[0]);

    let surface_items: Vec<ListItem> = match &state.active_session {
        Some(s) if !s.attached_clients.is_empty() => s
            .attached_clients
            .iter()
            .map(|c| {
                ListItem::new(Line::from(vec![
                    Span::styled("● ", Style::default().fg(OK)),
                    Span::raw(format!("{} ", c.client_id)),
                    Span::styled(view_mode_label(c.surface), Style::default().fg(WARN)),
                ]))
            })
            .collect(),
        _ => vec![ListItem::new(Line::styled(
            "(no surfaces)",
            Style::default().fg(MUTED),
        ))],
    };
    let surfaces_list = List::new(surface_items).block(
        Block::default()
            .title(" Surfaces ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(surfaces_list, chunks[1]);

    if show_compact_jobs {
        render_jobs_list_box(frame, chunks[2], state, 4);
    }
}

fn render_approvals_panel(frame: &mut Frame, area: Rect, state: &AppState) {
    let items: Vec<ListItem> = if state.pending_approvals.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no pending approvals)",
            Style::default().fg(MUTED),
        ))]
    } else {
        let mut list = Vec::new();
        for appr in &state.pending_approvals {
            let short_id = appr.approval_id.get(..12).unwrap_or(&appr.approval_id);
            list.push(ListItem::new(Line::from(vec![
                Span::styled("● ", Style::default().fg(WARN)),
                Span::styled(
                    appr.call.tool_name.clone(),
                    Style::default().fg(FG).add_modifier(Modifier::BOLD),
                ),
            ])));
            list.push(ListItem::new(Line::styled(
                format!("  {short_id} | /approve | /reject"),
                Style::default().fg(MUTED),
            )));
        }
        list
    };
    let box_widget = List::new(items).block(
        Block::default()
            .title(format!(" Approvals ({}) ", state.pending_approvals.len()))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if state.pending_approvals.is_empty() {
                MUTED
            } else {
                WARN
            })),
    );
    frame.render_widget(box_widget, area);
}

fn render_jobs_panel(frame: &mut Frame, area: Rect, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(5), Constraint::Min(4)])
        .split(area);

    let eng_lines = match &state.swarm_projection {
        Some(sw) => vec![
            Line::from(format!(
                "slots wr/ro: {}/{}  run: {}",
                sw.free_writer_idle, sw.free_readonly_idle, sw.running_jobs
            )),
            Line::from(format!(
                "conc wr/glb: {}/{}",
                sw.effective_writer_concurrency, sw.effective_global_concurrency
            )),
            Line::from(vec![
                Span::styled(
                    format!("NH:{} ", sw.needs_human_count),
                    Style::default().fg(if sw.needs_human_count > 0 {
                        WARN
                    } else {
                        MUTED
                    }),
                ),
                Span::styled(
                    format!("STOP:{}", sw.stopped_count),
                    Style::default().fg(MUTED),
                ),
            ]),
        ],
        None => match &state.engine_status {
            Some(st) => vec![
                Line::from(format!("pid: {}  port: {}", st.pid, st.port)),
                Line::from(format!(
                    "run: {}  queued: {}",
                    st.running_jobs, st.queued_jobs
                )),
                Line::from(format!(
                    "free wr/ro: {}/{}",
                    st.free_writer_idle, st.free_readonly_idle
                )),
            ],
            None => vec![Line::styled("disconnected", Style::default().fg(MUTED))],
        },
    };
    let eng_box = Paragraph::new(eng_lines).block(
        Block::default()
            .title(" Swarm / Engine 4771 ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(eng_box, chunks[0]);
    if let Some(sw) = &state.swarm_projection {
        render_swarm_workers_box(frame, chunks[1], sw, 8);
    } else {
        render_jobs_list_box(frame, chunks[1], state, 6);
    }
}

fn render_swarm_workers_box(
    frame: &mut Frame,
    area: Rect,
    sw: &soma_core::SwarmProjection,
    limit: usize,
) {
    let items: Vec<ListItem> = if sw.workers.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no swarm workers)",
            Style::default().fg(MUTED),
        ))]
    } else {
        let mut rows = Vec::new();
        for w in sw.workers.iter().take(limit) {
            let short_id = w.job_id.get(..12).unwrap_or(&w.job_id);
            let (tag, color) = match w.state {
                soma_core::SwarmWorkerState::NeedsHuman => ("NEEDS_HUMAN", WARN),
                soma_core::SwarmWorkerState::Stopped => ("STOPPED", MUTED),
                soma_core::SwarmWorkerState::Running => ("RUNNING", ACCENT),
                soma_core::SwarmWorkerState::Queued => ("QUEUED", FG),
                soma_core::SwarmWorkerState::Completed => ("DONE", OK),
                soma_core::SwarmWorkerState::Failed => ("FAILED", ERR),
            };
            rows.push(ListItem::new(Line::from(vec![
                Span::raw(format!("{short_id} ")),
                Span::styled(tag, Style::default().fg(color).add_modifier(Modifier::BOLD)),
            ])));
            if let Some(wt) = &w.worktree_path {
                let short_wt: String = wt.chars().take(28).collect();
                rows.push(ListItem::new(Line::styled(
                    format!("  wt:{short_wt}"),
                    Style::default().fg(MUTED),
                )));
            }
            if let Some(diff) = &w.diff_summary {
                rows.push(ListItem::new(Line::styled(
                    format!("  diff:{diff}"),
                    Style::default().fg(ACCENT),
                )));
            }
            if let Some(reason) = &w.block_reason {
                let short_r: String = reason.chars().take(28).collect();
                rows.push(ListItem::new(Line::styled(
                    format!("  !{short_r}"),
                    Style::default().fg(color),
                )));
            }
        }
        rows
    };
    let box_widget = List::new(items).block(
        Block::default()
            .title(" Swarm Workers ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(box_widget, area);
}

fn render_jobs_list_box(frame: &mut Frame, area: Rect, state: &AppState, limit: usize) {
    let job_items: Vec<ListItem> = if state.engine_jobs.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no jobs)",
            Style::default().fg(MUTED),
        ))]
    } else {
        state
            .engine_jobs
            .iter()
            .take(limit)
            .map(|j| {
                let short_id = j.job_id.get(..14).unwrap_or(&j.job_id);
                let color = match j.status.as_str() {
                    "completed" => OK,
                    "running" => ACCENT,
                    "failed" => ERR,
                    _ => WARN,
                };
                ListItem::new(Line::from(vec![
                    Span::raw(format!("{short_id} ")),
                    Span::styled(j.status.clone(), Style::default().fg(color)),
                ]))
            })
            .collect()
    };
    let jobs_box = List::new(job_items).block(
        Block::default()
            .title(" 4771 Jobs ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(jobs_box, area);
}

fn render_extensions_panel(frame: &mut Frame, area: Rect, state: &AppState) {
    let items: Vec<ListItem> = if state.extensions.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no extensions)",
            Style::default().fg(MUTED),
        ))]
    } else {
        let mut rows = Vec::new();
        for ext in &state.extensions {
            let (badge, color) = match ext.health {
                ExtensionHealth::Active => ("Active", OK),
                ExtensionHealth::Disabled => ("Disabled", MUTED),
                ExtensionHealth::Incompatible => ("Incompatible", ERR),
                ExtensionHealth::Degraded => ("Degraded", WARN),
            };
            rows.push(ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{} ", ext.id),
                    Style::default().fg(FG).add_modifier(Modifier::BOLD),
                ),
                Span::styled(badge, Style::default().fg(color)),
            ])));
            if ext.mcp_servers_count > 0 {
                let mcp_txt = match ext.mcp_runtime_status {
                    Some(McpRuntimeStatus::Running) => "running",
                    Some(McpRuntimeStatus::Degraded) => "degraded",
                    Some(McpRuntimeStatus::Stopped) | None => "stopped",
                };
                rows.push(ListItem::new(Line::styled(
                    format!("  mcp={mcp_txt} ({} tools)", ext.mcp_tools_count),
                    Style::default().fg(MUTED),
                )));
            }
            if let Some(diag) = &ext.diagnostic {
                let short: String = diag.chars().take(36).collect();
                rows.push(ListItem::new(Line::styled(
                    format!("  ! {short}"),
                    Style::default().fg(WARN),
                )));
            }
        }
        rows
    };

    let ext_box = List::new(items).block(
        Block::default()
            .title(format!(" Extensions ({}) ", state.extensions.len()))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(ext_box, area);
}

fn render_usage_panel(frame: &mut Frame, area: Rect, state: &AppState) {
    let show_summary = area.height >= 10;
    let list_area = if show_summary {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(5), Constraint::Min(4)])
            .split(area);

        let summary_lines = if let Some(bd) = &state.usage_breakdown {
            let hit = bd
                .real_cache_hit_rate_pct
                .or(bd.overall_cache_hit_rate_pct)
                .map_or_else(|| "n/a".to_string(), |p| format!("{p:.1}%"));
            vec![
                Line::from(vec![
                    Span::styled(
                        format!("calls:{} ", bd.total_calls),
                        Style::default().fg(FG).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("Real:{} ", bd.real_billed_calls),
                        Style::default().fg(OK),
                    ),
                    Span::styled(
                        format!("Mock:{}", bd.simulated_calls),
                        Style::default().fg(WARN),
                    ),
                ]),
                Line::from(format!(
                    "in:{} c:{} out:{}",
                    bd.total_input_tokens, bd.total_cached_input_tokens, bd.total_output_tokens
                )),
                Line::from(format!("reas:{} hit:{hit}", bd.total_reasoning_tokens)),
            ]
        } else {
            let real = state
                .usage_calls
                .iter()
                .filter(|c| c.provenance == UsageProvenance::RealProviderReceipt)
                .count();
            let sim = state
                .usage_calls
                .iter()
                .filter(|c| c.provenance == UsageProvenance::SimulatedMockServer)
                .count();
            let total_in: u64 = state
                .usage_calls
                .iter()
                .map(|c| c.input_tokens.unwrap_or(0))
                .sum();
            let total_out: u64 = state
                .usage_calls
                .iter()
                .map(|c| c.output_tokens.unwrap_or(0))
                .sum();
            let total_reas: u64 = state
                .usage_calls
                .iter()
                .map(|c| c.reasoning_tokens.unwrap_or(0))
                .sum();
            vec![
                Line::from(vec![
                    Span::styled(
                        format!("calls:{} ", state.usage_calls.len()),
                        Style::default().fg(FG).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("Real:{real} "), Style::default().fg(OK)),
                    Span::styled(format!("Mock:{sim}"), Style::default().fg(WARN)),
                ]),
                Line::from(format!("in:{total_in} out:{total_out}")),
                Line::from(format!("reas:{total_reas}")),
            ]
        };
        let summary_box = Paragraph::new(summary_lines).block(
            Block::default()
                .title(" Usage Summary ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(MUTED)),
        );
        frame.render_widget(summary_box, chunks[0]);
        chunks[1]
    } else {
        area
    };

    let items: Vec<ListItem> = if state.usage_calls.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no usage calls yet; run /usage)",
            Style::default().fg(MUTED),
        ))]
    } else {
        let mut rows = Vec::new();
        for rec in state.usage_calls.iter().rev().take(12) {
            let badge = usage_provenance_badge(rec.provenance);
            let badge_color = match rec.provenance {
                UsageProvenance::RealProviderReceipt => OK,
                UsageProvenance::SimulatedMockServer => WARN,
                UsageProvenance::EstimatedUnavailable => MUTED,
            };
            let short_model: String = rec.model_id.chars().take(18).collect();
            rows.push(ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{short_model} "),
                    Style::default().fg(FG).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("[{badge}]"),
                    Style::default()
                        .fg(badge_color)
                        .add_modifier(Modifier::BOLD),
                ),
            ])));
            let in_t = rec
                .input_tokens
                .map_or_else(|| "-".to_string(), |v| v.to_string());
            let c_t = rec
                .cached_input_tokens
                .map_or_else(|| "-".to_string(), |v| v.to_string());
            let out_t = rec
                .output_tokens
                .map_or_else(|| "-".to_string(), |v| v.to_string());
            let r_t = rec
                .reasoning_tokens
                .map_or_else(|| "-".to_string(), |v| v.to_string());
            rows.push(ListItem::new(Line::styled(
                format!("  i:{in_t} c:{c_t} o:{out_t} r:{r_t} {}ms", rec.latency_ms),
                Style::default().fg(MUTED),
            )));
        }
        rows
    };

    let calls_box = List::new(items).block(
        Block::default()
            .title(format!(" Usage Calls ({}) ", state.usage_calls.len()))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(calls_box, list_area);
}

fn render_feed(frame: &mut Frame, area: Rect, terminal_width: u16, state: &AppState) {
    let mut lines = Vec::new();
    for entry in &state.feed {
        if let Some(card) = &entry.tool_card {
            lines.extend(render_tool_card_lines(card));
        } else {
            let color = match entry.kind {
                FeedKind::User => ACCENT,
                FeedKind::Assistant => OK,
                FeedKind::System => MUTED,
                FeedKind::Plan => Color::Magenta,
                FeedKind::Engine => WARN,
                FeedKind::Memory => Color::Blue,
                FeedKind::Error => ERR,
            };
            lines.push(Line::styled(
                format!("▸ {}", entry.title),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
            for body_line in entry.body.lines() {
                lines.push(Line::raw(format!("  {body_line}")));
            }
        }
        if let Some(diff) = &entry.diff {
            lines.extend(render_diff_lines_with_annotations(
                diff,
                terminal_width,
                area.width,
                &state.staged_annotations,
            ));
        }
        lines.push(Line::raw(""));
    }

    let feed = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((state.scroll, 0))
        .block(
            Block::default()
                .title(format!(" Stream · {} ", state.status_line))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(MUTED)),
        );
    frame.render_widget(feed, area);
}

fn render_tool_card_lines(card: &ToolCardMeta) -> Vec<Line<'static>> {
    let (status_badge, status_color) = match card.status {
        ToolCardStatus::Running => ("⟳ RUN", WARN),
        ToolCardStatus::Success => ("✓ OK", OK),
        ToolCardStatus::Failed => ("✗ ERR", ERR),
    };
    let mut header = vec![
        Span::styled(
            format!("╭─ {status_badge} "),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            card.tool_name.clone(),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(mode) = &card.access_mode {
        header.push(Span::styled(
            format!(" ({mode})"),
            Style::default().fg(MUTED),
        ));
    }
    if let Some(ms) = card.elapsed_ms {
        header.push(Span::styled(
            format!(" · {ms}ms"),
            Style::default().fg(ACCENT),
        ));
    }
    if let Some(sbox) = &card.sandbox_badge {
        header.push(Span::styled(
            format!(" [{sbox}]"),
            Style::default().fg(if sbox.contains("DEGRADED") {
                WARN
            } else {
                MUTED
            }),
        ));
    }

    let mut lines = vec![Line::from(header)];
    if !card.arguments_preview.is_empty() {
        let arg_first = card.arguments_preview.lines().next().unwrap_or("");
        lines.push(Line::styled(
            format!("│ args: {arg_first}"),
            Style::default().fg(MUTED),
        ));
    }

    let (hidden, visible) = card.visible_output_lines();
    let total_lines = hidden + visible.len();
    if hidden > 0 {
        lines.push(Line::styled(
            format!("│ … ({hidden} earlier lines hidden · Ctrl+O to expand)"),
            Style::default().fg(WARN),
        ));
    } else if !card.collapsed && total_lines > TOOL_COLLAPSED_TAIL_LINES {
        lines.push(Line::styled(
            format!("│ ▼ ({total_lines} lines expanded · Ctrl+O to collapse)"),
            Style::default().fg(ACCENT),
        ));
    }
    for out_line in visible {
        lines.push(Line::raw(format!("│ {out_line}")));
    }
    lines.push(Line::styled("╰─", Style::default().fg(MUTED)));
    lines
}

fn render_telemetry_bar(frame: &mut Frame, area: Rect, state: &AppState) {
    let t = &state.telemetry;
    let bar = t.context_gauge_bar(8);
    let prefix_kb = t.prefix_bytes as f64 / 1024.0;
    let fold_note = if t.compacted {
        format!(" folded:{}", t.folded_segments)
    } else {
        String::new()
    };
    let speed_color = if t.prefill_heartbeat.is_some() {
        WARN
    } else if t.is_streaming {
        ACCENT
    } else {
        MUTED
    };
    let cache_color = if t.cache_hit_rate_pct().is_some() {
        OK
    } else {
        MUTED
    };

    let mut spans = vec![
        Span::styled(" Ctx:[", Style::default().fg(MUTED)),
        Span::styled(bar, Style::default().fg(ACCENT)),
        Span::styled(
            format!("] {prefix_kb:.1}KB{fold_note}"),
            Style::default().fg(MUTED),
        ),
        Span::raw(" │ "),
        Span::styled(t.cache_hit_label(), Style::default().fg(cache_color)),
        Span::raw(" │ "),
        Span::styled(t.token_summary_label(), Style::default().fg(FG)),
        Span::raw(" │ "),
        Span::styled(t.speed_label(), Style::default().fg(speed_color)),
        Span::raw(" │ "),
        Span::styled(
            format!("Real:{}", state.real_billed_receipts),
            Style::default().fg(if state.real_billed_receipts > 0 {
                OK
            } else {
                MUTED
            }),
        ),
        Span::raw(" "),
        Span::styled(
            format!("Mock:{}", state.simulated_receipts),
            Style::default().fg(if state.simulated_receipts > 0 {
                WARN
            } else {
                MUTED
            }),
        ),
    ];
    if let Some(sp) = &state.sandbox_probe {
        spans.push(Span::raw(" │ "));
        let label = soma_core::sandbox::sandbox_badge_label(sp.active, sp, true);
        if sp.is_kernel_enforced() {
            spans.push(Span::styled(
                label,
                Style::default().fg(OK).add_modifier(Modifier::BOLD),
            ));
        } else if label == "FAIL-CLOSED" {
            spans.push(Span::styled(
                label,
                Style::default().fg(ERR).add_modifier(Modifier::BOLD),
            ));
        } else if sp.degraded_reason.is_some() {
            spans.push(Span::styled(
                label,
                Style::default().fg(WARN).add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled("Sbox:off", Style::default().fg(MUTED)));
        }
    }
    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_footer(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    show_approval_bar: bool,
    show_plan_banner: bool,
    input_visible_lines: u16,
) {
    let input_box_h = input_visible_lines + 2;
    let (banner_area, input_area, hints_area) = if show_approval_bar || show_plan_banner {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(input_box_h),
                Constraint::Length(1),
            ])
            .split(area);
        (Some(chunks[0]), chunks[1], chunks[2])
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(input_box_h), Constraint::Length(1)])
            .split(area);
        (None, chunks[0], chunks[1])
    };

    if let Some(bar_area) = banner_area {
        if show_approval_bar {
            render_inline_approval_bar(frame, bar_area, state);
        } else if show_plan_banner {
            render_plan_review_banner(frame, bar_area, state);
        }
    }

    let is_reject_mode = state.approval_focus.reject_reason_for.is_some();
    let (border_color, title) = if is_reject_mode {
        (
            ERR,
            " Reject Feedback (Enter sends to model · Esc cancels) ",
        )
    } else if state.is_turn_running {
        (WARN, " Running · Esc to cancel ")
    } else {
        (ACCENT, "")
    };

    let (cursor_row, cursor_col) = state.composer.cursor_row_col();
    let scroll_y = cursor_row.saturating_sub(input_visible_lines.saturating_sub(1) as usize) as u16;
    let inner_w = input_area.width.saturating_sub(4).max(1) as usize;
    let scroll_x = cursor_col.saturating_sub(inner_w.saturating_sub(1)) as u16;

    let display_lines: Vec<Line<'static>> = if state.composer.is_empty() {
        vec![Line::raw("> ")]
    } else {
        state
            .composer
            .text()
            .split('\n')
            .enumerate()
            .map(|(i, l)| {
                let prefix = if i == 0 { "> " } else { "· " };
                Line::raw(format!("{prefix}{l}"))
            })
            .collect()
    };

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color));
    if !title.is_empty() {
        block = block.title(title);
    }
    let input = Paragraph::new(display_lines)
        .style(Style::default().fg(FG))
        .scroll((scroll_y, scroll_x))
        .block(block);
    frame.render_widget(input, input_area);

    // Position terminal cursor inside the composer when no blocking modal owns focus.
    if state.session_picker.is_none()
        && state.rewind_picker.is_none()
        && !state.approval_focus.diff_modal_open
    {
        let cur_y = input_area
            .y
            .saturating_add(1)
            .saturating_add((cursor_row as u16).saturating_sub(scroll_y))
            .min(input_area.bottom().saturating_sub(2));
        let cur_x = input_area
            .x
            .saturating_add(3)
            .saturating_add((cursor_col as u16).saturating_sub(scroll_x))
            .min(input_area.right().saturating_sub(2));
        frame.set_cursor_position(Position::new(cur_x, cur_y));
    }

    let hint_text = if is_reject_mode {
        " Enter:Send rejection reason to model | Esc:Cancel feedback"
    } else if !state.pending_approvals.is_empty() && state.composer.is_empty() {
        " y:一次 | s:本会话 | a:永久规则 | n:拒绝 | e:拒绝并反馈 | v:Diff | Tab:下一个 | Esc:取消"
    } else if show_plan_banner && state.composer.is_empty() {
        " p:批准执行 | r:驳回计划 | /:Cmd | @file | Ctrl+O:Tools | Esc:Cancel | Ctrl+D:Quit"
    } else {
        " Enter:Send | Shift+Enter:Newline | /:Cmd | @file | Ctrl+O:Tools | Esc:Cancel/Clear | 2xEsc:Rewind | Ctrl+D:Quit"
    };
    let hints = Paragraph::new(Line::styled(hint_text, Style::default().fg(MUTED)));
    frame.render_widget(hints, hints_area);
}

fn render_inline_approval_bar(frame: &mut Frame, area: Rect, state: &AppState) {
    let total = state.pending_approvals.len();
    let idx = state
        .approval_focus
        .selected_idx
        .min(total.saturating_sub(1));
    let Some(appr) = state.pending_approvals.get(idx) else {
        return;
    };
    let short_id = appr.approval_id.get(..12).unwrap_or(&appr.approval_id);
    let summary_first = appr.summary.lines().next().unwrap_or("");
    let action_hint = if state.composer.is_empty() {
        "[y] 一次  [s] 本会话  [a] 永久规则  [n] 拒绝  [e] 拒绝并反馈  [v] Diff  [Tab] 下一个"
    } else {
        "(清空输入以启用单键 y/s/a/n/e/v)"
    };
    let bar = Paragraph::new(vec![Line::from(vec![
        Span::styled(
            format!(" {summary_first} "),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("· {action_hint}"), Style::default().fg(WARN)),
    ])])
    .block(
        Block::default()
            .title(format!(
                " APPROVAL [{}/{total}] · {} · {short_id} ",
                idx + 1,
                appr.call.tool_name
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(WARN)),
    );
    frame.render_widget(bar, area);
}

fn render_plan_review_banner(frame: &mut Frame, area: Rect, state: &AppState) {
    let Some(plan) = &state.pending_plan_review else {
        return;
    };
    let step_count = plan.steps.len();
    let action_hint = if state.composer.is_empty() {
        "[p] 批准执行  [r] 驳回计划"
    } else {
        "(清空输入以启用 [p]/[r] 或用 /plan-approve /plan-reject)"
    };
    let bar = Paragraph::new(vec![Line::from(vec![
        Span::styled(
            format!(" {} ({step_count} steps) ", plan.title),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("· {action_hint}"),
            Style::default().fg(Color::Magenta),
        ),
    ])])
    .block(
        Block::default()
            .title(format!(" PLAN REVIEW · {} ", plan.plan_id))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Magenta)),
    );
    frame.render_widget(bar, area);
}

fn render_palette_overlay(frame: &mut Frame, footer_area: Rect, state: &AppState) {
    let Some(palette) = &state.palette else {
        return;
    };
    if palette.items.is_empty() {
        return;
    }
    let max_rows = 8usize.min(palette.items.len());
    let height = (max_rows as u16) + 2;
    let y = footer_area.y.saturating_sub(height);
    let width = footer_area.width.clamp(20, 96);
    let overlay_area = Rect::new(footer_area.x, y, width, height.min(footer_area.y));
    if overlay_area.height < 3 {
        return;
    }

    let scroll_start = if palette.selected >= max_rows {
        palette.selected + 1 - max_rows
    } else {
        0
    };
    let mut rows = Vec::with_capacity(max_rows);
    for (offset, cand) in palette
        .items
        .iter()
        .skip(scroll_start)
        .take(max_rows)
        .enumerate()
    {
        let abs_idx = scroll_start + offset;
        let is_selected = abs_idx == palette.selected;
        let base_fg = if is_selected { Color::Black } else { FG };
        let base_bg = if is_selected { ACCENT } else { Color::Reset };
        let hi_fg = if is_selected { Color::Black } else { WARN };
        let mut spans = vec![Span::styled(
            if is_selected { "▸ " } else { "  " },
            Style::default().fg(base_fg).bg(base_bg),
        )];
        for (ci, ch) in cand.label.chars().enumerate() {
            let is_match = cand.match_indices.contains(&ci);
            let style = if is_match {
                Style::default()
                    .fg(hi_fg)
                    .bg(base_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(base_fg).bg(base_bg)
            };
            spans.push(Span::styled(ch.to_string(), style));
        }
        spans.push(Span::styled(
            format!("  [{}] ", cand.badge),
            Style::default()
                .fg(if is_selected { Color::Black } else { ACCENT })
                .bg(base_bg),
        ));
        let desc_short: String = cand.description.chars().take(42).collect();
        spans.push(Span::styled(
            desc_short,
            Style::default()
                .fg(if is_selected { Color::Black } else { MUTED })
                .bg(base_bg),
        ));
        rows.push(ListItem::new(Line::from(spans)));
    }

    let title = match palette.mode {
        PaletteMode::SlashCommand => {
            format!(" Commands (/{}) · Tab/Enter · Esc ", palette.query)
        }
        PaletteMode::AtFile => {
            format!(" Workspace Files (@{}) · Tab/Enter · Esc ", palette.query)
        }
    };
    frame.render_widget(Clear, overlay_area);
    let list = List::new(rows).block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(list, overlay_area);
}

fn render_approval_diff_modal(frame: &mut Frame, root: Rect, state: &AppState) {
    let Some(appr) = state.focused_approval() else {
        return;
    };
    let modal = centered_rect(90, 80, root);
    let mut lines = vec![
        Line::styled(
            format!("Tool: {} | Reason: {}", appr.call.tool_name, appr.reason),
            Style::default().fg(WARN).add_modifier(Modifier::BOLD),
        ),
        Line::raw(format!("Summary: {}", appr.summary)),
        Line::raw(""),
    ];
    if let Some(diff) = &appr.unified_diff {
        lines.extend(render_diff_lines_with_annotations(
            diff,
            modal.width,
            modal.width.saturating_sub(2),
            &state.staged_annotations,
        ));
    } else {
        let pretty = serde_json::to_string_pretty(&appr.call.arguments).unwrap_or_default();
        for l in pretty.lines() {
            lines.push(Line::raw(format!("  {l}")));
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "[y] 一次  [s] 本会话  [a] 永久规则  [n] 拒绝  [e] 拒绝并反馈  [v] Diff  [Tab] 下一个  [Esc] 关闭  [↑/↓/PgUp/PgDn] 滚动",
        Style::default().fg(ACCENT),
    ));

    frame.render_widget(Clear, modal);
    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((state.approval_focus.diff_scroll, 0))
        .block(
            Block::default()
                .title(format!(" Approval Diff · {} ", appr.approval_id))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(WARN)),
        );
    frame.render_widget(widget, modal);
}

fn render_rewind_picker_modal(frame: &mut Frame, root: Rect, state: &AppState) {
    let Some(picker) = &state.rewind_picker else {
        return;
    };
    let modal = centered_rect(76, 55, root);
    let items: Vec<ListItem> = if picker.checkpoints.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no checkpoints available)",
            Style::default().fg(MUTED),
        ))]
    } else {
        picker
            .checkpoints
            .iter()
            .enumerate()
            .map(|(i, cp)| {
                let is_sel = i == picker.selected;
                let style = if is_sel {
                    Style::default()
                        .fg(Color::Black)
                        .bg(ACCENT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(FG)
                };
                let marker = if is_sel { "▸ " } else { "  " };
                ListItem::new(Line::styled(
                    format!(
                        "{marker}{} | turn #{} | {} | files={}",
                        cp.checkpoint_id,
                        cp.turn_index,
                        cp.label,
                        cp.files.len()
                    ),
                    style,
                ))
            })
            .collect()
    };

    frame.render_widget(Clear, modal);
    let list = List::new(items).block(
        Block::default()
            .title(" Quick Rewind (Enter:Restore · p:Preview · ↑/↓:Select · Esc:Close) ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(list, modal);
}

fn render_session_picker_modal(frame: &mut Frame, root: Rect, state: &AppState) {
    let Some(picker) = &state.session_picker else {
        return;
    };
    let modal = centered_rect(86, 65, root);
    let items: Vec<ListItem> = if picker.entries.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no persisted sessions found)",
            Style::default().fg(MUTED),
        ))]
    } else {
        picker
            .entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let is_sel = i == picker.selected;
                let style = if is_sel {
                    Style::default()
                        .fg(Color::Black)
                        .bg(ACCENT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(FG)
                };
                let marker = if is_sel { "▸ " } else { "  " };
                ListItem::new(Line::styled(
                    format!(
                        "{marker}{} | {} turns | {} | {} | {}",
                        entry.session_id,
                        entry.turn_count,
                        entry.model_id,
                        entry.permission_mode.as_str(),
                        entry.last_activity_summary
                    ),
                    style,
                ))
            })
            .collect()
    };

    frame.render_widget(Clear, modal);
    let list = List::new(items).block(
        Block::default()
            .title(" Resume Session (Enter:Resume · ↑/↓:Select · Esc:Cancel) ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(list, modal);
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}
