use axon_protocol::UsageProvenance;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, Paragraph, Wrap};
use soma_core::{ExtensionHealth, McpRuntimeStatus};

use crate::{
    AppState, FeedKind, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, SidebarPanel,
    render_diff_lines_with_annotations, usage_provenance_badge, view_mode_label,
};

const ACCENT: Color = Color::Cyan;
const OK: Color = Color::Green;
const WARN: Color = Color::Yellow;
const ERR: Color = Color::Red;
const MUTED: Color = Color::DarkGray;
const FG: Color = Color::White;

/// Renders the complete **Axon Soma** terminal UI into `frame`.
pub fn render(frame: &mut Frame, state: &AppState) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
            Constraint::Length(4),
        ])
        .split(frame.area());

    render_header(frame, outer[0], state);
    render_body(frame, outer[1], frame.area().width, state);
    render_telemetry_bar(frame, outer[2], state);
    render_footer(frame, outer[3], state);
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

fn render_footer(frame: &mut Frame, area: Rect, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Length(1)])
        .split(area);

    let input = Paragraph::new(format!("> {}", state.input))
        .style(Style::default().fg(FG))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT)),
        );
    frame.render_widget(input, chunks[0]);

    let hints = Paragraph::new(Line::styled(
        " Enter:Send | Tab:@file | !cmd | /setup | /doctor | ?:Keys | Ctrl+B:Panel | Alt+1-5 | Alt+[/] | Ctrl+T:Mode | Esc:Quit",
        Style::default().fg(MUTED),
    ));
    frame.render_widget(hints, chunks[1]);
}
