use std::collections::BTreeSet;

use soma_core::CustomCommandEntry;

use crate::extract_trailing_at_fragment;

const MAX_AT_FILE_CANDIDATES: usize = 50;

/// Active floating completion palette mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteMode {
    SlashCommand,
    AtFile,
}

/// One scored candidate row rendered inside the floating completion overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteCandidate {
    pub label: String,
    pub insert_text: String,
    pub description: String,
    pub badge: String,
    pub needs_arg: bool,
    pub score: i32,
    pub match_indices: Vec<usize>,
}

/// Live state of the floating `/` command palette or `@file` fuzzy selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    pub mode: PaletteMode,
    pub query: String,
    pub replace_start: usize,
    pub replace_end: usize,
    pub preserved_suffix: String,
    pub items: Vec<PaletteCandidate>,
    pub selected: usize,
}

impl PaletteState {
    /// Moves selection up one item, wrapping to the bottom.
    pub fn select_prev(&mut self) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
    }

    /// Moves selection down one item, wrapping to the top.
    pub fn select_next(&mut self) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
    }

    /// Returns the currently highlighted candidate, if any.
    #[must_use]
    pub fn selected_item(&self) -> Option<&PaletteCandidate> {
        self.items.get(self.selected)
    }

    /// Returns `(replacement_text, execute_immediately)` when accepting the highlighted item.
    #[must_use]
    pub fn accept_text(&self, for_enter: bool) -> Option<(String, bool)> {
        let item = self.selected_item()?;
        match self.mode {
            PaletteMode::SlashCommand => {
                if for_enter && !item.needs_arg {
                    Some((item.insert_text.clone(), true))
                } else if item.needs_arg {
                    Some((format!("{} ", item.insert_text), false))
                } else {
                    Some((item.insert_text.clone(), false))
                }
            }
            PaletteMode::AtFile => Some((
                format!("@{}{}", item.insert_text, self.preserved_suffix),
                false,
            )),
        }
    }

    /// Stable token key representing the trigger context so `Esc` dismissal sticks until changed.
    #[must_use]
    pub fn trigger_key(&self) -> String {
        let prefix = match self.mode {
            PaletteMode::SlashCommand => "/",
            PaletteMode::AtFile => "@",
        };
        format!(
            "{prefix}:{}:{}{}",
            self.replace_start, self.query, self.preserved_suffix
        )
    }
}

/// Static descriptor for a built-in slash command shown in the `/` palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinSlashSpec {
    pub command: &'static str,
    pub description: &'static str,
    pub needs_arg: bool,
}

/// Returns all built-in slash commands exposed in the floating `/` palette.
#[must_use]
pub const fn builtin_slash_catalog() -> &'static [BuiltinSlashSpec] {
    &[
        BuiltinSlashSpec {
            command: "/setup",
            description: "First-run 30s model & pool guide",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/doctor",
            description: "Run bridge, sandbox, skill & MCP diagnostics",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/help",
            description: "Show available commands",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/keys",
            description: "Show keyboard shortcuts cheatsheet",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/new",
            description: "Create and attach a new session <id>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/switch",
            description: "Switch to existing session <id>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/fork",
            description: "Fork current session into <new_id>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/rewind",
            description: "List or restore checkpoint [cp_id|turn]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/mode",
            description: "Switch surface mode <studio|geek|tui>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/perm",
            description: "Show or set <plan|safe|auto_edit|full_auto|ask_all>",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/panel",
            description: "Switch sidebar tab <sess|appr|jobs|ext|usage>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/live",
            description: "Send live streaming turn <msg>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/gateway",
            description: "Inspect configured model gateway",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/model",
            description: "Switch active model <id>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/tier",
            description: "Show or set model tier <planner|executor|fast|fallback>",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/plan-approve",
            description: "Approve pending plan review and execute",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/plan-reject",
            description: "Reject pending plan review [reason]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/reflect",
            description: "Reflect trajectory or promote/rollback <id>",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/usage",
            description: "Show token & cost receipt breakdown",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/skills",
            description: "List discovered SKILL.md skills",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/rules",
            description: "Show workspace permission rules",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/tools",
            description: "List built-in and MCP tools",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/ls",
            description: "List workspace files [path]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/read",
            description: "Read workspace file <path>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/grep",
            description: "Search workspace text <query>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/approve",
            description: "Approve pending tool call [id]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/reject",
            description: "Reject pending tool call [id]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/ext",
            description: "List or toggle extensions [on|off|restart <id>]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/jobs",
            description: "Refresh :4771 engine jobs",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/swarm",
            description: "Refresh swarm projection",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/slots",
            description: "Inspect healthy slots, exclusions & LAN coprocessor",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/race",
            description: "Show latest Best-of-N worktree race report & apply hint",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/dispatch",
            description: "Dispatch task to :4771 <prompt>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/engine",
            description: "Refresh :4771 engine status",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/diff",
            description: "Show workspace git diff",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/note",
            description: "Add line annotation <file>:<s[-e]> <txt>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/notes",
            description: "List staged diff annotations",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/notes-clear",
            description: "Clear staged diff annotations",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/feed-notes",
            description: "Feed staged annotations to model [instr]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/apply",
            description: "Apply worktree changes <wt> <files...>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/commit",
            description: "Commit workspace changes <msg>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/pr-draft",
            description: "Generate PR draft markdown [title]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/mem",
            description: "Write memory entry <topic> <text>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/recall",
            description: "Recall memory entries <query>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/audit",
            description: "Export rollout audit digest",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/compact",
            description: "Compact session context [title]",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/cache",
            description: "Show cache economics report",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/cancel",
            description: "Cancel active running turn",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/bg",
            description: "List or stop background processes",
            needs_arg: false,
        },
        BuiltinSlashSpec {
            command: "/attach",
            description: "Stage local image attachment <path>",
            needs_arg: true,
        },
        BuiltinSlashSpec {
            command: "/quit",
            description: "Exit soma-tui",
            needs_arg: false,
        },
    ]
}

/// Case-insensitive subsequence fuzzy scorer returning `(score, matched_char_indices)`.
#[must_use]
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<(i32, Vec<usize>)> {
    let q_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q_chars.is_empty() {
        return Some((0, Vec::new()));
    }
    let c_chars: Vec<char> = candidate.chars().collect();
    let c_lower: Vec<char> = c_chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();

    let last_slash = c_chars.iter().rposition(|&c| c == '/');
    let full = score_subsequence(&q_chars, &c_chars, &c_lower, 0, last_slash);

    // Also try matching strictly within the filename segment so e.g. `"ui"` prefers
    // `apps/soma-tui/src/ui.rs` over `u_internal/alpha/beta.rs` or matching `soma-tui`.
    let base = last_slash.and_then(|slash_idx| {
        let start = slash_idx + 1;
        if start >= c_chars.len() {
            return None;
        }
        let (mut s, idxs) = score_subsequence(&q_chars, &c_chars, &c_lower, start, last_slash)?;
        let base_lower = &c_lower[start..];
        if base_lower == q_chars.as_slice() {
            s += 120;
        } else if base_lower.starts_with(&q_chars) {
            s += 70;
        }
        Some((s, idxs))
    });

    match (full, base) {
        (Some(f), Some(b)) => Some(if b.0 >= f.0 { b } else { f }),
        (Some(f), None) => Some(f),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn score_subsequence(
    q_chars: &[char],
    c_chars: &[char],
    c_lower: &[char],
    start_offset: usize,
    last_slash: Option<usize>,
) -> Option<(i32, Vec<usize>)> {
    let mut matched = Vec::with_capacity(q_chars.len());
    let mut score: i32 = 0;
    let mut q_idx = 0usize;
    let mut prev_match: Option<usize> = None;

    for (c_idx, &ch) in c_lower.iter().enumerate().skip(start_offset) {
        if q_idx < q_chars.len() && ch == q_chars[q_idx] {
            matched.push(c_idx);
            let is_boundary = c_idx == 0
                || matches!(c_chars[c_idx - 1], '/' | '_' | '-' | '.' | ' ' | ':' | '\\');
            if is_boundary {
                score += 25;
            }
            if let Some(prev) = prev_match {
                let gap = c_idx.saturating_sub(prev + 1) as i32;
                if gap == 0 {
                    score += 15;
                } else {
                    score -= gap.min(12);
                }
            }
            if last_slash.is_some_and(|slash_idx| c_idx > slash_idx) {
                score += 10;
            }
            prev_match = Some(c_idx);
            q_idx += 1;
        }
    }

    if q_idx != q_chars.len() {
        return None;
    }

    if start_offset == 0 {
        if c_lower == q_chars {
            score += 100;
        } else if c_lower.starts_with(q_chars) {
            score += 50;
        }
    }
    score -= (c_chars.len() as i32).min(80) / 4;
    Some((score, matched))
}

/// Computes the active floating palette state for the composer buffer and cursor position.
#[must_use]
pub fn compute_palette(
    text: &str,
    cursor: usize,
    custom_commands: &[CustomCommandEntry],
    workspace_files: Option<&[String]>,
) -> Option<PaletteState> {
    let mut safe_cursor = cursor.min(text.len());
    while safe_cursor > 0 && !text.is_char_boundary(safe_cursor) {
        safe_cursor -= 1;
    }
    let prefix = &text[..safe_cursor];

    // Case 1: Leading slash command palette (no whitespace before cursor).
    if text.starts_with('/') && !prefix.contains(char::is_whitespace) {
        let query = &prefix[1..];
        let mut items = Vec::new();
        let mut seen = BTreeSet::new();

        for spec in builtin_slash_catalog() {
            let name = spec.command.trim_start_matches('/');
            if let Some((score, mut idxs)) = fuzzy_score(query, name) {
                // Shift match indices by 1 to account for leading '/'.
                for i in &mut idxs {
                    *i += 1;
                }
                seen.insert(name.to_ascii_lowercase());
                items.push(PaletteCandidate {
                    label: spec.command.to_string(),
                    insert_text: spec.command.to_string(),
                    description: spec.description.to_string(),
                    badge: if spec.needs_arg { "arg" } else { "cmd" }.to_string(),
                    needs_arg: spec.needs_arg,
                    score,
                    match_indices: idxs,
                });
            }
        }

        for custom in custom_commands {
            if seen.contains(&custom.name.to_ascii_lowercase()) {
                continue;
            }
            if let Some((score, mut idxs)) = fuzzy_score(query, &custom.name) {
                for i in &mut idxs {
                    *i += 1;
                }
                let cmd_label = format!("/{}", custom.name);
                let needs_arg = custom.template.contains("$ARGUMENTS");
                items.push(PaletteCandidate {
                    label: cmd_label.clone(),
                    insert_text: cmd_label,
                    description: custom.description.clone(),
                    badge: format!("custom·{}", custom.scope),
                    needs_arg,
                    score,
                    match_indices: idxs,
                });
            }
        }

        items.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.label.len().cmp(&b.label.len()))
                .then_with(|| a.label.cmp(&b.label))
        });
        if items.is_empty() {
            return None;
        }
        return Some(PaletteState {
            mode: PaletteMode::SlashCommand,
            query: query.to_string(),
            replace_start: 0,
            replace_end: safe_cursor,
            preserved_suffix: String::new(),
            items,
            selected: 0,
        });
    }

    // Case 2: Trailing `@file` fuzzy selector (preserving `#L10-L30` suffix).
    if let Some((at_idx, frag)) = extract_trailing_at_fragment(prefix) {
        let (path_query, preserved_suffix) = match frag.split_once('#') {
            Some((p, rest)) => (p, format!("#{rest}")),
            None => (frag, String::new()),
        };
        let norm_query = path_query.replace('\\', "/");
        let files = workspace_files.unwrap_or(&[]);
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();

        for raw in files {
            let norm = raw.replace('\\', "/");
            if norm.is_empty() || !seen.insert(norm.clone()) {
                continue;
            }
            if let Some((score, match_indices)) = fuzzy_score(&norm_query, &norm) {
                items.push(PaletteCandidate {
                    label: norm.clone(),
                    insert_text: norm,
                    description: if preserved_suffix.is_empty() {
                        "workspace file".to_string()
                    } else {
                        format!("keeps {preserved_suffix}")
                    },
                    badge: "file".to_string(),
                    needs_arg: false,
                    score,
                    match_indices,
                });
            }
        }

        items.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.label.len().cmp(&b.label.len()))
                .then_with(|| a.label.cmp(&b.label))
        });
        items.truncate(MAX_AT_FILE_CANDIDATES);
        if items.is_empty() {
            return None;
        }
        return Some(PaletteState {
            mode: PaletteMode::AtFile,
            query: path_query.to_string(),
            replace_start: at_idx,
            replace_end: safe_cursor,
            preserved_suffix,
            items,
            selected: 0,
        });
    }

    None
}
