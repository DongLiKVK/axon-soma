use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, Paragraph, Wrap};

use crate::{AppState, FeedKind, view_mode_label};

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
            Constraint::Length(4),
        ])
        .split(frame.area());

    render_header(frame, outer[0], state);
    render_body(frame, outer[1], state);
    render_footer(frame, outer[2], state);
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
        Some(_) => ("4771 DEGRADED".to_string(), WARN),
        None => ("4771 OFFLINE".to_string(), MUTED),
    };

    let (gw_label, gw_color) = match &state.gateway_status {
        Some(gw) if gw.configured => ("GW: live", OK),
        _ => ("GW: dry-run", MUTED),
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
    spans.push(Span::raw("  │  "));
    spans.push(Span::styled(
        format!(
            "Real:{} Sim:{}",
            state.real_billed_receipts, state.simulated_receipts
        ),
        Style::default().fg(MUTED),
    ));
    let line = Line::from(spans);

    let header = Paragraph::new(line).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(header, area);
}

fn render_body(frame: &mut Frame, area: Rect, state: &AppState) {
    if state.show_sidebar && area.width >= 72 {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(28), Constraint::Min(40)])
            .split(area);
        render_sidebar(frame, split[0], state);
        render_feed(frame, split[1], state);
    } else {
        render_feed(frame, area, state);
    }
}

fn render_sidebar(frame: &mut Frame, area: Rect, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(4),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Length(7),
        ])
        .split(area);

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
                let marker = if Some(s.session_id.as_str()) == active_id {
                    "▸ "
                } else {
                    "  "
                };
                let style = if Some(s.session_id.as_str()) == active_id {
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
            "(none)",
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

    let eng_lines = match &state.engine_status {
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
    };
    let eng_box = Paragraph::new(eng_lines).block(
        Block::default()
            .title(" Engine 4771 ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(MUTED)),
    );
    frame.render_widget(eng_box, chunks[2]);

    let job_items: Vec<ListItem> = if state.engine_jobs.is_empty() {
        vec![ListItem::new(Line::styled(
            "(no jobs)",
            Style::default().fg(MUTED),
        ))]
    } else {
        state
            .engine_jobs
            .iter()
            .take(5)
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
    frame.render_widget(jobs_box, chunks[3]);
}

fn render_feed(frame: &mut Frame, area: Rect, state: &AppState) {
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
        " Enter:Send Ctrl+T:Mode /tools /ls /read /grep /approve /reject /switch /live /jobs /engine /help Esc:Quit",
        Style::default().fg(MUTED),
    ));
    frame.render_widget(hints, chunks[1]);
}
