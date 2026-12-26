use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Maximum number of history entries retained in memory and on disk.
pub const MAX_HISTORY_ENTRIES: usize = 200;

/// Minimum number of lines before a pasted block is folded into a placeholder token.
pub const PASTE_FOLD_MIN_LINES: usize = 5;

/// Minimum UTF-8 byte length before a pasted block is folded into a placeholder token.
pub const PASTE_FOLD_MIN_BYTES: usize = 256;

/// History JSONL filename stored inside `<data_dir>/`.
pub const HISTORY_FILENAME: &str = "tui_history.jsonl";

const SECRET_PATTERNS: &[&str] = &[
    "api_key=",
    "apikey=",
    "secret=",
    "password=",
    "passwd=",
    "token=",
    "bearer ",
    "sk-",
    "sk_live_",
    "sk_test_",
    "ghp_",
    "github_pat_",
    "xoxb-",
    "aiza",
    "akia",
    "mdcg1.",
    "tk_",
    "-----begin ",
    "openai_api_key",
    "anthropic_api_key",
    "deepseek_api_key",
    "gemini_api_key",
    "axon_mcp_token",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryRecord {
    ts_ms: u64,
    text: String,
}

/// Folded large paste block referenced by a short placeholder inside the composer buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteBlock {
    pub id: usize,
    pub placeholder: String,
    pub content: String,
    pub line_count: usize,
}

/// UTF-8-safe multiline prompt editor with bracketed-paste folding and persisted history.
#[derive(Debug, Clone)]
pub struct InputComposer {
    text: String,
    cursor: usize,
    pasted_blocks: Vec<PasteBlock>,
    next_paste_id: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    draft_backup: Option<String>,
    history_path: Option<PathBuf>,
}

impl Default for InputComposer {
    fn default() -> Self {
        Self::new()
    }
}

impl InputComposer {
    /// Creates an empty in-memory [`InputComposer`] without disk persistence.
    #[must_use]
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            pasted_blocks: Vec::new(),
            next_paste_id: 1,
            history: Vec::new(),
            history_index: None,
            draft_backup: None,
            history_path: None,
        }
    }

    /// Creates an [`InputComposer`] backed by a JSONL history file at `path`.
    #[must_use]
    pub fn with_history_path(path: PathBuf) -> Self {
        let history = load_history_jsonl(&path);
        Self {
            history,
            history_path: Some(path),
            ..Self::new()
        }
    }

    /// Returns the raw visible text buffer (including paste placeholders).
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the current cursor byte offset (always a valid UTF-8 char boundary).
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Returns `true` when the editor contains no characters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Returns the number of logical lines in the buffer (minimum 1).
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.text.bytes().filter(|&b| b == b'\n').count() + 1
    }

    /// Returns the loaded history entries (oldest first, newest last).
    #[must_use]
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Returns active folded paste blocks attached to the current draft.
    #[must_use]
    pub fn pasted_blocks(&self) -> &[PasteBlock] {
        &self.pasted_blocks
    }

    /// Returns the configured history JSONL path, if any.
    #[must_use]
    pub fn history_path(&self) -> Option<&Path> {
        self.history_path.as_deref()
    }

    /// Replaces the entire buffer with `value`, moving the cursor to the end.
    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.cursor = self.text.len();
        self.pasted_blocks.clear();
        self.history_index = None;
        self.draft_backup = None;
    }

    /// Clears the current draft, paste blocks, and history navigation state.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.pasted_blocks.clear();
        self.history_index = None;
        self.draft_backup = None;
    }

    /// Inserts a single Unicode scalar value at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        self.leave_history_mode();
        self.ensure_cursor_boundary();
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    /// Inserts a newline (`\n`) at the cursor without submitting.
    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// Inserts an arbitrary UTF-8 string at the cursor.
    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.leave_history_mode();
        self.ensure_cursor_boundary();
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    /// Handles a bracketed-paste payload without triggering submission.
    ///
    /// Line endings are normalized to `\n`. Large pastes (`>= 5` lines or `>= 256` bytes)
    /// are folded into a `[Pasted N lines]` placeholder and expanded on submit.
    pub fn handle_paste(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        let normalized = normalize_line_endings(raw);
        let line_count = normalized.bytes().filter(|&b| b == b'\n').count() + 1;
        if line_count >= PASTE_FOLD_MIN_LINES || normalized.len() >= PASTE_FOLD_MIN_BYTES {
            let base = format!("[Pasted {line_count} lines]");
            let placeholder = if self.text.contains(&base) {
                format!("[Pasted {line_count} lines #{}]", self.next_paste_id)
            } else {
                base
            };
            let id = self.next_paste_id;
            self.next_paste_id = self.next_paste_id.saturating_add(1);
            self.insert_str(&placeholder);
            self.pasted_blocks.push(PasteBlock {
                id,
                placeholder,
                content: normalized,
                line_count,
            });
        } else {
            self.insert_str(&normalized);
        }
    }

    /// Returns the draft with all still-present paste placeholders expanded to full content.
    #[must_use]
    pub fn expanded_text(&self) -> String {
        if self.pasted_blocks.is_empty() {
            return self.text.clone();
        }
        let mut out = self.text.clone();
        for block in &self.pasted_blocks {
            if let Some(idx) = out.find(&block.placeholder) {
                out.replace_range(idx..idx + block.placeholder.len(), &block.content);
            }
        }
        out
    }

    /// Expands folded pastes, records history (if non-blank & secret-free), clears buffer,
    /// and returns the text to submit.
    pub fn take_submission(&mut self) -> String {
        let expanded = self.expanded_text();
        self.record_history(&expanded);
        self.clear();
        expanded
    }

    /// Moves the cursor one UTF-8 character left.
    pub fn move_left(&mut self) {
        self.ensure_cursor_boundary();
        if let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev;
        }
    }

    /// Moves the cursor one UTF-8 character right.
    pub fn move_right(&mut self) {
        self.ensure_cursor_boundary();
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    /// Moves the cursor to the start of the current line (`Home` / `Ctrl+A`).
    pub fn move_home(&mut self) {
        self.ensure_cursor_boundary();
        self.cursor = self.current_line_start();
    }

    /// Moves the cursor to the end of the current line (`End` / `Ctrl+E`).
    pub fn move_end(&mut self) {
        self.ensure_cursor_boundary();
        self.cursor = self.current_line_end();
    }

    /// Deletes the UTF-8 character immediately before the cursor (`Backspace`).
    pub fn backspace(&mut self) {
        self.leave_history_mode();
        self.ensure_cursor_boundary();
        if let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(prev..self.cursor);
            self.cursor = prev;
            self.prune_removed_paste_blocks();
        }
    }

    /// Deletes the UTF-8 character at the cursor (`Delete`).
    pub fn delete_forward(&mut self) {
        self.leave_history_mode();
        self.ensure_cursor_boundary();
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + ch.len_utf8());
            self.prune_removed_paste_blocks();
        }
    }

    /// Deletes the word preceding the cursor (`Ctrl+W`).
    ///
    /// If the cursor sits immediately after a newline, removes that newline.
    pub fn delete_prev_word(&mut self) {
        self.leave_history_mode();
        self.ensure_cursor_boundary();
        if self.cursor == 0 {
            return;
        }
        let line_start = self.current_line_start();
        if self.cursor == line_start {
            // Immediately after '\n': remove the newline only.
            self.text.drain(self.cursor - 1..self.cursor);
            self.cursor -= 1;
            self.prune_removed_paste_blocks();
            return;
        }

        let before = &self.text[line_start..self.cursor];
        let mut cut_rel = before.len();
        let mut skipped_ws = false;
        for (idx, ch) in before.char_indices().rev() {
            if !skipped_ws {
                if ch.is_whitespace() {
                    cut_rel = idx;
                } else {
                    skipped_ws = true;
                    cut_rel = idx;
                }
            } else if ch.is_whitespace() {
                break;
            } else {
                cut_rel = idx;
            }
        }
        let cut_abs = line_start + cut_rel;
        if cut_abs < self.cursor {
            self.text.drain(cut_abs..self.cursor);
            self.cursor = cut_abs;
            self.prune_removed_paste_blocks();
        }
    }

    /// Deletes from the start of the current line to the cursor (`Ctrl+U`).
    pub fn delete_to_line_start(&mut self) {
        self.leave_history_mode();
        self.ensure_cursor_boundary();
        let line_start = self.current_line_start();
        if line_start < self.cursor {
            self.text.drain(line_start..self.cursor);
            self.cursor = line_start;
            self.prune_removed_paste_blocks();
        }
    }

    /// Deletes from the cursor to the end of the current line (`Ctrl+K`).
    ///
    /// When the cursor is already at a line break (`\n`), deletes that newline.
    pub fn delete_to_line_end(&mut self) {
        self.leave_history_mode();
        self.ensure_cursor_boundary();
        let line_end = self.current_line_end();
        if self.cursor < line_end {
            self.text.drain(self.cursor..line_end);
            self.prune_removed_paste_blocks();
        } else if self.cursor < self.text.len() && self.text.as_bytes()[self.cursor] == b'\n' {
            self.text.drain(self.cursor..self.cursor + 1);
            self.prune_removed_paste_blocks();
        }
    }

    /// Moves cursor up one line preserving char column, or steps to previous history entry on line 0.
    pub fn move_up(&mut self) -> bool {
        self.ensure_cursor_boundary();
        let line_start = self.current_line_start();
        if line_start == 0 {
            return self.history_prev();
        }
        let col_chars = self.text[line_start..self.cursor].chars().count();
        let prev_end = line_start - 1;
        let prev_start = self.text[..prev_end].rfind('\n').map_or(0, |idx| idx + 1);
        self.cursor = byte_index_at_char_col(&self.text, prev_start, prev_end, col_chars);
        true
    }

    /// Moves cursor down one line preserving char column, or steps to next history entry on last line.
    pub fn move_down(&mut self) -> bool {
        self.ensure_cursor_boundary();
        let line_end = self.current_line_end();
        if line_end >= self.text.len() {
            return self.history_next();
        }
        let line_start = self.current_line_start();
        let col_chars = self.text[line_start..self.cursor].chars().count();
        let next_start = line_end + 1;
        let next_end = self.text[next_start..]
            .find('\n')
            .map_or(self.text.len(), |rel| next_start + rel);
        self.cursor = byte_index_at_char_col(&self.text, next_start, next_end, col_chars);
        true
    }

    /// Navigates backward into history, saving the current draft on first step.
    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next_idx = match self.history_index {
            None => {
                self.draft_backup = Some(self.text.clone());
                self.history.len() - 1
            }
            Some(0) => return false,
            Some(i) => i - 1,
        };
        self.history_index = Some(next_idx);
        self.text = self.history[next_idx].clone();
        self.cursor = self.text.len();
        true
    }

    /// Navigates forward through history, restoring the saved draft past the newest entry.
    pub fn history_next(&mut self) -> bool {
        let Some(curr) = self.history_index else {
            return false;
        };
        if curr + 1 < self.history.len() {
            let next_idx = curr + 1;
            self.history_index = Some(next_idx);
            self.text = self.history[next_idx].clone();
            self.cursor = self.text.len();
        } else {
            self.history_index = None;
            self.text = self.draft_backup.take().unwrap_or_default();
            self.cursor = self.text.len();
        }
        true
    }

    /// Records a submitted line into history (deduped, capped at 200, skipping secrets)
    /// and persists to JSONL when a `history_path` is configured.
    pub fn record_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() || contains_secret_pattern(trimmed) {
            return;
        }
        if self.history.last().is_some_and(|last| last == trimmed) {
            return;
        }
        self.history.push(trimmed.to_string());
        let overflow = self.history.len().saturating_sub(MAX_HISTORY_ENTRIES);
        if overflow > 0 {
            self.history.drain(0..overflow);
        }
        if let Some(path) = &self.history_path {
            if overflow > 0 {
                let _ = rewrite_history_jsonl(path, &self.history);
            } else {
                let _ = append_history_jsonl(path, trimmed);
            }
        }
    }

    /// Replaces `byte_start..byte_end` (safely snapped to char boundaries) with `replacement`
    /// and places the cursor immediately after the inserted text.
    pub fn replace_range(&mut self, byte_start: usize, byte_end: usize, replacement: &str) {
        self.leave_history_mode();
        let start = clamp_char_boundary(&self.text, byte_start);
        let end = clamp_char_boundary(&self.text, byte_end).max(start);
        self.text.replace_range(start..end, replacement);
        self.cursor = start + replacement.len();
        self.prune_removed_paste_blocks();
    }

    /// Computes `(line_idx, display_col)` using terminal display widths (CJK/fullwidth = 2).
    #[must_use]
    pub fn cursor_row_col(&self) -> (usize, usize) {
        let clamped = clamp_char_boundary(&self.text, self.cursor);
        let before = &self.text[..clamped];
        let line_idx = before.bytes().filter(|&b| b == b'\n').count();
        let line_start = before.rfind('\n').map_or(0, |idx| idx + 1);
        let display_col: usize = before[line_start..].chars().map(char_display_width).sum();
        (line_idx, display_col)
    }

    fn current_line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |idx| idx + 1)
    }

    fn current_line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |rel| self.cursor + rel)
    }

    fn leave_history_mode(&mut self) {
        self.history_index = None;
        self.draft_backup = None;
    }

    fn ensure_cursor_boundary(&mut self) {
        self.cursor = clamp_char_boundary(&self.text, self.cursor);
    }

    fn prune_removed_paste_blocks(&mut self) {
        if self.pasted_blocks.is_empty() {
            return;
        }
        let text = &self.text;
        self.pasted_blocks
            .retain(|block| text.contains(&block.placeholder));
    }
}

/// Returns `true` if `text` appears to contain an API key, token, password, or private key marker.
#[must_use]
pub fn contains_secret_pattern(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    SECRET_PATTERNS.iter().any(|pat| lower.contains(pat))
}

/// Estimates terminal cell width for a Unicode scalar value without external crates.
#[must_use]
pub fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if cp == 0 || ch.is_control() {
        return 0;
    }
    // Combining diacritical marks & variation selectors
    if matches!(
        cp,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F
    ) {
        return 0;
    }
    // East Asian Wide / Fullwidth / common CJK / Emoji blocks
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F9FF
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

/// Computes total display column width of `s`.
#[must_use]
pub fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn normalize_line_endings(raw: &str) -> String {
    raw.replace("\r\n", "\n").replace('\r', "\n")
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn byte_index_at_char_col(s: &str, line_start: usize, line_end: usize, target_col: usize) -> usize {
    let slice = &s[line_start..line_end];
    match slice.char_indices().nth(target_col) {
        Some((rel, _)) => line_start + rel,
        None => line_end,
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn load_history_jsonl(path: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<HistoryRecord>(trimmed) else {
            continue;
        };
        let entry = rec.text.trim();
        if entry.is_empty() || contains_secret_pattern(entry) {
            continue;
        }
        if out.last().is_some_and(|last: &String| last == entry) {
            continue;
        }
        out.push(entry.to_string());
    }
    let overflow = out.len().saturating_sub(MAX_HISTORY_ENTRIES);
    if overflow > 0 {
        out.drain(0..overflow);
    }
    out
}

fn append_history_jsonl(path: &Path, entry: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let rec = HistoryRecord {
        ts_ms: now_epoch_ms(),
        text: entry.to_string(),
    };
    let mut line = serde_json::to_string(&rec).unwrap_or_default();
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())
}

fn rewrite_history_jsonl(path: &Path, entries: &[String]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let ts_ms = now_epoch_ms();
    let mut buf = String::new();
    for entry in entries {
        let rec = HistoryRecord {
            ts_ms,
            text: entry.clone(),
        };
        if let Ok(line) = serde_json::to_string(&rec) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    fs::write(path, buf)
}
