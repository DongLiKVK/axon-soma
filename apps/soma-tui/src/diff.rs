use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Minimum total terminal width (in columns) required for side-by-side diff rendering.
pub const SIDE_BY_SIDE_MIN_WIDTH: u16 = 100;

const MIN_PANE_WIDTH_FOR_SPLIT: u16 = 44;

/// Classification of a single aligned row in a parsed unified diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffRowKind {
    HunkHeader,
    Context,
    Added,
    Removed,
    Modified,
}

/// One aligned row ready for either side-by-side or single-column rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    pub kind: DiffRowKind,
    pub old_line: Option<usize>,
    pub old_text: String,
    pub new_line: Option<usize>,
    pub new_text: String,
}

/// Structured representation of a unified diff block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiff {
    pub header_lines: Vec<String>,
    pub rows: Vec<DiffRow>,
}

/// Parses a unified diff string into aligned rows while safely tolerating non-numeric headers.
#[must_use]
pub fn parse_unified_diff(raw: &str) -> ParsedDiff {
    let mut header_lines = Vec::new();
    let mut rows = Vec::new();
    let mut old_ln: usize = 1;
    let mut new_ln: usize = 1;
    let mut pending_removed: Vec<(Option<usize>, String)> = Vec::new();
    let mut pending_added: Vec<(Option<usize>, String)> = Vec::new();

    for line in raw.lines() {
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            flush_pending(&mut rows, &mut pending_removed, &mut pending_added);
            header_lines.push(line.to_string());
        } else if line.starts_with("@@ ") || line.starts_with("@@") {
            flush_pending(&mut rows, &mut pending_removed, &mut pending_added);
            if let Some((o, n)) = parse_hunk_starts(line) {
                old_ln = o;
                new_ln = n;
            }
            rows.push(DiffRow {
                kind: DiffRowKind::HunkHeader,
                old_line: None,
                old_text: line.to_string(),
                new_line: None,
                new_text: String::new(),
            });
        } else if let Some(rest) = line.strip_prefix('-') {
            pending_removed.push((Some(old_ln), rest.to_string()));
            old_ln = old_ln.saturating_add(1);
        } else if let Some(rest) = line.strip_prefix('+') {
            pending_added.push((Some(new_ln), rest.to_string()));
            new_ln = new_ln.saturating_add(1);
        } else {
            flush_pending(&mut rows, &mut pending_removed, &mut pending_added);
            let content = line.strip_prefix(' ').unwrap_or(line);
            rows.push(DiffRow {
                kind: DiffRowKind::Context,
                old_line: Some(old_ln),
                old_text: content.to_string(),
                new_line: Some(new_ln),
                new_text: content.to_string(),
            });
            old_ln = old_ln.saturating_add(1);
            new_ln = new_ln.saturating_add(1);
        }
    }
    flush_pending(&mut rows, &mut pending_removed, &mut pending_added);

    ParsedDiff { header_lines, rows }
}

/// Renders a unified diff as side-by-side columns when wide (`>= 100` cols) or unified otherwise.
#[must_use]
pub fn render_diff_lines(raw: &str, terminal_width: u16, pane_width: u16) -> Vec<Line<'static>> {
    if terminal_width >= SIDE_BY_SIDE_MIN_WIDTH && pane_width >= MIN_PANE_WIDTH_FOR_SPLIT {
        render_side_by_side(raw, pane_width)
    } else {
        render_unified(raw)
    }
}

fn render_side_by_side(raw: &str, pane_width: u16) -> Vec<Line<'static>> {
    let parsed = parse_unified_diff(raw);
    let col_w = ((pane_width.saturating_sub(6) as usize).saturating_sub(3) / 2).max(12);
    let mut lines = Vec::new();

    for h in &parsed.header_lines {
        lines.push(Line::styled(
            format!("  {h}"),
            Style::default().fg(Color::Cyan),
        ));
    }

    let left_head = fit_width("Old", col_w);
    let right_head = fit_width("New", col_w);
    lines.push(Line::from(vec![
        Span::raw("  "),
        Span::styled(
            left_head,
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            right_head,
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    let sep = "─".repeat(col_w);
    lines.push(Line::styled(
        format!("  {sep}─┼─{sep}"),
        Style::default().fg(Color::DarkGray),
    ));

    for row in &parsed.rows {
        match row.kind {
            DiffRowKind::HunkHeader => {
                lines.push(Line::styled(
                    format!("  {}", row.old_text),
                    Style::default().fg(Color::Magenta),
                ));
            }
            DiffRowKind::Removed => {
                let left = fit_width(&format_side(row.old_line, '-', &row.old_text), col_w);
                let right = " ".repeat(col_w);
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(left, Style::default().fg(Color::Red)),
                    Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
                    Span::raw(right),
                ]));
            }
            DiffRowKind::Added => {
                let left = " ".repeat(col_w);
                let right = fit_width(&format_side(row.new_line, '+', &row.new_text), col_w);
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::raw(left),
                    Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(right, Style::default().fg(Color::Green)),
                ]));
            }
            DiffRowKind::Modified => {
                let left = fit_width(&format_side(row.old_line, '-', &row.old_text), col_w);
                let right = fit_width(&format_side(row.new_line, '+', &row.new_text), col_w);
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(left, Style::default().fg(Color::Red)),
                    Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(right, Style::default().fg(Color::Green)),
                ]));
            }
            DiffRowKind::Context => {
                let left = fit_width(&format_side(row.old_line, ' ', &row.old_text), col_w);
                let right = fit_width(&format_side(row.new_line, ' ', &row.new_text), col_w);
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(left, Style::default().fg(Color::White)),
                    Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(right, Style::default().fg(Color::White)),
                ]));
            }
        }
    }
    lines
}

fn render_unified(raw: &str) -> Vec<Line<'static>> {
    raw.lines()
        .map(|line| {
            let style = if line.starts_with("+++ ") || line.starts_with("--- ") {
                Style::default().fg(Color::Cyan)
            } else if line.starts_with("@@") {
                Style::default().fg(Color::Magenta)
            } else if line.starts_with('+') {
                Style::default().fg(Color::Green)
            } else if line.starts_with('-') {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::White)
            };
            Line::styled(format!("  {line}"), style)
        })
        .collect()
}

fn flush_pending(
    rows: &mut Vec<DiffRow>,
    removed: &mut Vec<(Option<usize>, String)>,
    added: &mut Vec<(Option<usize>, String)>,
) {
    let pair_count = removed.len().max(added.len());
    for i in 0..pair_count {
        match (removed.get(i), added.get(i)) {
            (Some((old_ln, old_txt)), Some((new_ln, new_txt))) => rows.push(DiffRow {
                kind: DiffRowKind::Modified,
                old_line: *old_ln,
                old_text: old_txt.clone(),
                new_line: *new_ln,
                new_text: new_txt.clone(),
            }),
            (Some((old_ln, old_txt)), None) => rows.push(DiffRow {
                kind: DiffRowKind::Removed,
                old_line: *old_ln,
                old_text: old_txt.clone(),
                new_line: None,
                new_text: String::new(),
            }),
            (None, Some((new_ln, new_txt))) => rows.push(DiffRow {
                kind: DiffRowKind::Added,
                old_line: None,
                old_text: String::new(),
                new_line: *new_ln,
                new_text: new_txt.clone(),
            }),
            (None, None) => {}
        }
    }
    removed.clear();
    added.clear();
}

fn parse_hunk_starts(line: &str) -> Option<(usize, usize)> {
    let inner = line.strip_prefix("@@")?.trim();
    let end = inner.find("@@")?;
    let header = inner[..end].trim();
    let mut parts = header.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start.max(1), new_start.max(1)))
}

fn format_side(line_no: Option<usize>, marker: char, text: &str) -> String {
    match line_no {
        Some(n) => format!("{n:>3} {marker}{text}"),
        None => format!("    {marker}{text}"),
    }
}

fn fit_width(s: &str, width: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= width {
        let mut out = String::with_capacity(s.len() + (width - char_count));
        out.push_str(s);
        for _ in char_count..width {
            out.push(' ');
        }
        return out;
    }
    if width <= 1 {
        return s.chars().take(width).collect();
    }
    let mut out: String = s.chars().take(width - 1).collect();
    out.push('…');
    out
}
