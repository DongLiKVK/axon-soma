//! Standalone pure-Rust text matching, globbing, `.gitignore` filtering, and
//! multi-hunk unified diff utilities.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

// ============================================================================
// 1. Thompson NFA Linear-Time Regex Engine (`SimpleRegex`)
// ============================================================================

/// A linear-time regular expression engine backed by a Thompson NFA.
///
/// Guarantees $O(N \cdot |S|)$ matching time with zero catastrophic backtracking.
#[derive(Debug, Clone)]
pub struct SimpleRegex {
    states: Vec<NfaState>,
    start: usize,
    case_insensitive: bool,
}

#[derive(Debug, Clone)]
enum NfaState {
    Match,
    Split(usize, usize),
    Jump(usize),
    AnchorStart(usize),
    AnchorEnd(usize),
    Consume(CharMatcher, usize),
}

#[derive(Debug, Clone)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug, Clone)]
enum CharMatcher {
    Literal(char),
    AnyExceptNewline,
    Digit(bool),
    Word(bool),
    Space(bool),
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

impl CharMatcher {
    fn matches(&self, ch: char, case_insensitive: bool) -> bool {
        match self {
            Self::Literal(target) => {
                if case_insensitive {
                    ch.eq_ignore_ascii_case(target)
                } else {
                    ch == *target
                }
            }
            Self::AnyExceptNewline => ch != '\n',
            Self::Digit(positive) => ch.is_ascii_digit() == *positive,
            Self::Word(positive) => (ch.is_ascii_alphanumeric() || ch == '_') == *positive,
            Self::Space(positive) => ch.is_whitespace() == *positive,
            Self::Class { negated, items } => {
                let mut matched = false;
                for item in items {
                    let hit = match item {
                        ClassItem::Char(c) => {
                            if case_insensitive {
                                ch.eq_ignore_ascii_case(c)
                            } else {
                                ch == *c
                            }
                        }
                        ClassItem::Range(lo, hi) => {
                            if case_insensitive && ch.is_ascii_alphabetic() {
                                let lo_c = ch.to_ascii_lowercase();
                                let hi_c = ch.to_ascii_uppercase();
                                (*lo..=*hi).contains(&ch)
                                    || (*lo..=*hi).contains(&lo_c)
                                    || (*lo..=*hi).contains(&hi_c)
                            } else {
                                (*lo..=*hi).contains(&ch)
                            }
                        }
                        ClassItem::Digit(positive) => ch.is_ascii_digit() == *positive,
                        ClassItem::Word(positive) => {
                            (ch.is_ascii_alphanumeric() || ch == '_') == *positive
                        }
                        ClassItem::Space(positive) => ch.is_whitespace() == *positive,
                    };
                    if hit {
                        matched = true;
                        break;
                    }
                }
                if *negated { !matched } else { matched }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum RegexAst {
    Empty,
    AnchorStart,
    AnchorEnd,
    Atom(CharMatcher),
    Concat(Vec<RegexAst>),
    Alt(Vec<RegexAst>),
    ZeroOrOne(Box<RegexAst>),
    ZeroOrMore(Box<RegexAst>),
    OneOrMore(Box<RegexAst>),
}

struct RegexParser {
    chars: Vec<char>,
    pos: usize,
}

impl RegexParser {
    fn new(pattern: &str) -> Self {
        Self {
            chars: pattern.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.chars.get(self.pos).copied()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse(mut self) -> Result<RegexAst, String> {
        let ast = self.parse_alt()?;
        if let Some(ch) = self.peek() {
            return Err(format!("unexpected '{ch}' at position {}", self.pos));
        }
        Ok(ast)
    }

    fn parse_alt(&mut self) -> Result<RegexAst, String> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.next();
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap_or(RegexAst::Empty))
        } else {
            Ok(RegexAst::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<RegexAst, String> {
        let mut parts = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == '|' || ch == ')' {
                break;
            }
            let atom = self.parse_atom()?;
            let quantified = self.parse_quantifier(atom)?;
            parts.push(quantified);
        }
        match parts.len() {
            0 => Ok(RegexAst::Empty),
            1 => Ok(parts.pop().unwrap_or(RegexAst::Empty)),
            _ => Ok(RegexAst::Concat(parts)),
        }
    }

    fn parse_quantifier(&mut self, atom: RegexAst) -> Result<RegexAst, String> {
        let Some(q) = self.peek() else {
            return Ok(atom);
        };
        if !matches!(q, '*' | '+' | '?') {
            return Ok(atom);
        }
        if matches!(atom, RegexAst::AnchorStart | RegexAst::AnchorEnd) {
            return Err(format!("quantifier '{q}' cannot follow an anchor"));
        }
        self.next();
        let node = match q {
            '*' => RegexAst::ZeroOrMore(Box::new(atom)),
            '+' => RegexAst::OneOrMore(Box::new(atom)),
            '?' => RegexAst::ZeroOrOne(Box::new(atom)),
            _ => unreachable!(),
        };
        if let Some(next_q) = self.peek()
            && matches!(next_q, '*' | '+' | '?')
        {
            return Err(format!(
                "unexpected consecutive quantifier '{next_q}' at position {}",
                self.pos
            ));
        }
        Ok(node)
    }

    fn parse_atom(&mut self) -> Result<RegexAst, String> {
        let Some(ch) = self.next() else {
            return Err("unexpected end of regex pattern".to_string());
        };
        match ch {
            '(' => {
                let inner = self.parse_alt()?;
                if self.next() != Some(')') {
                    return Err("unmatched '(' in regex pattern".to_string());
                }
                Ok(inner)
            }
            ')' => Err("unmatched ')' in regex pattern".to_string()),
            '[' => self.parse_class(),
            ']' => Err("unmatched ']' in regex pattern".to_string()),
            '*' | '+' | '?' => Err(format!(
                "quantifier '{ch}' has no preceding expression at position {}",
                self.pos.saturating_sub(1)
            )),
            '^' => Ok(RegexAst::AnchorStart),
            '$' => Ok(RegexAst::AnchorEnd),
            '.' => Ok(RegexAst::Atom(CharMatcher::AnyExceptNewline)),
            '\\' => self.parse_escape(),
            lit => Ok(RegexAst::Atom(CharMatcher::Literal(lit))),
        }
    }

    fn parse_escape(&mut self) -> Result<RegexAst, String> {
        let Some(ch) = self.next() else {
            return Err("trailing backslash in regex pattern".to_string());
        };
        let matcher = match ch {
            'd' => CharMatcher::Digit(true),
            'D' => CharMatcher::Digit(false),
            'w' => CharMatcher::Word(true),
            'W' => CharMatcher::Word(false),
            's' => CharMatcher::Space(true),
            'S' => CharMatcher::Space(false),
            'n' => CharMatcher::Literal('\n'),
            'r' => CharMatcher::Literal('\r'),
            't' => CharMatcher::Literal('\t'),
            other => CharMatcher::Literal(other),
        };
        Ok(RegexAst::Atom(matcher))
    }

    fn parse_class(&mut self) -> Result<RegexAst, String> {
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };

        let mut items = Vec::new();
        let mut first = true;

        loop {
            let Some(ch) = self.next() else {
                return Err("unmatched '[' in regex pattern".to_string());
            };
            if ch == ']' && !first {
                break;
            }
            first = false;

            let item = if ch == '\\' {
                self.parse_class_escape()?
            } else {
                ClassItem::Char(ch)
            };

            if let ClassItem::Char(start_ch) = item
                && self.peek() == Some('-')
                && self.chars.get(self.pos + 1).copied() != Some(']')
            {
                self.next(); // consume '-'
                let Some(end_raw) = self.next() else {
                    return Err("unmatched '[' in regex pattern".to_string());
                };
                let end_ch = if end_raw == '\\' {
                    match self.parse_class_escape()? {
                        ClassItem::Char(c) => c,
                        _ => {
                            return Err("character class range cannot end with shorthand escape"
                                .to_string());
                        }
                    }
                } else {
                    end_raw
                };
                if start_ch > end_ch {
                    return Err(format!(
                        "invalid character class range '{start_ch}-{end_ch}'"
                    ));
                }
                items.push(ClassItem::Range(start_ch, end_ch));
            } else {
                items.push(item);
            }
        }

        Ok(RegexAst::Atom(CharMatcher::Class { negated, items }))
    }

    fn parse_class_escape(&mut self) -> Result<ClassItem, String> {
        let Some(ch) = self.next() else {
            return Err("trailing backslash in character class".to_string());
        };
        Ok(match ch {
            'd' => ClassItem::Digit(true),
            'D' => ClassItem::Digit(false),
            'w' => ClassItem::Word(true),
            'W' => ClassItem::Word(false),
            's' => ClassItem::Space(true),
            'S' => ClassItem::Space(false),
            'n' => ClassItem::Char('\n'),
            'r' => ClassItem::Char('\r'),
            't' => ClassItem::Char('\t'),
            other => ClassItem::Char(other),
        })
    }
}

struct NfaBuilder {
    states: Vec<NfaState>,
}

impl NfaBuilder {
    fn new() -> Self {
        Self { states: Vec::new() }
    }

    fn push(&mut self, state: NfaState) -> usize {
        let idx = self.states.len();
        self.states.push(state);
        idx
    }

    fn compile(&mut self, ast: &RegexAst, next: usize) -> usize {
        match ast {
            RegexAst::Empty => next,
            RegexAst::AnchorStart => self.push(NfaState::AnchorStart(next)),
            RegexAst::AnchorEnd => self.push(NfaState::AnchorEnd(next)),
            RegexAst::Atom(matcher) => self.push(NfaState::Consume(matcher.clone(), next)),
            RegexAst::Concat(parts) => {
                let mut target = next;
                for part in parts.iter().rev() {
                    target = self.compile(part, target);
                }
                target
            }
            RegexAst::Alt(branches) => {
                let mut iter = branches.iter().rev();
                let Some(last) = iter.next() else {
                    return next;
                };
                let mut right = self.compile(last, next);
                for branch in iter {
                    let left = self.compile(branch, next);
                    right = self.push(NfaState::Split(left, right));
                }
                right
            }
            RegexAst::ZeroOrOne(inner) => {
                let inner_entry = self.compile(inner, next);
                self.push(NfaState::Split(inner_entry, next))
            }
            RegexAst::ZeroOrMore(inner) => {
                let split_idx = self.push(NfaState::Jump(0));
                let inner_entry = self.compile(inner, split_idx);
                self.states[split_idx] = NfaState::Split(inner_entry, next);
                split_idx
            }
            RegexAst::OneOrMore(inner) => {
                let split_idx = self.push(NfaState::Jump(0));
                let inner_entry = self.compile(inner, split_idx);
                self.states[split_idx] = NfaState::Split(inner_entry, next);
                inner_entry
            }
        }
    }
}

impl SimpleRegex {
    /// Compiles a regular expression into a linear-time Thompson NFA.
    pub fn compile(pattern: &str, case_insensitive: bool) -> Result<Self, String> {
        let ast = RegexParser::new(pattern).parse()?;
        let mut builder = NfaBuilder::new();
        let match_state = builder.push(NfaState::Match);
        let start = builder.compile(&ast, match_state);
        Ok(Self {
            states: builder.states,
            start,
            case_insensitive,
        })
    }

    /// Returns `true` if the pattern matches anywhere in `text`.
    #[must_use]
    pub fn is_match(&self, text: &str) -> bool {
        self.run_nfa(text, true).is_some()
    }

    /// Finds the leftmost-longest match in `text`, returning its byte range `(start, end)`.
    #[must_use]
    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        self.run_nfa(text, false)
    }

    fn run_nfa(&self, text: &str, stop_on_first_match: bool) -> Option<(usize, usize)> {
        let bytes = text.as_bytes();
        let num_states = self.states.len();
        let mut visited_gen = vec![0u64; num_states];
        let mut current_gen: u64 = 0;

        let mut seeds: Vec<(usize, usize)> = Vec::new();
        let mut next_seeds: Vec<(usize, usize)> = Vec::new();
        let mut active: Vec<(usize, usize)> = Vec::new();
        let mut stack: Vec<usize> = Vec::new();
        let mut best_match: Option<(usize, usize)> = None;

        let mut char_iter = text.char_indices().peekable();
        let mut byte_idx = 0usize;

        loop {
            let cur_char = char_iter.peek().copied();
            let at_line_start = byte_idx == 0 || bytes[byte_idx - 1] == b'\n';
            let at_line_end = byte_idx == bytes.len() || bytes[byte_idx] == b'\n';

            if best_match.is_none() {
                seeds.push((self.start, byte_idx));
            }

            current_gen += 1;
            active.clear();

            for &(seed_state, start_byte) in &seeds {
                if let Some((best_start, _)) = best_match
                    && start_byte > best_start
                {
                    continue;
                }
                if visited_gen[seed_state] == current_gen {
                    continue;
                }
                stack.clear();
                stack.push(seed_state);
                while let Some(st) = stack.pop() {
                    if visited_gen[st] == current_gen {
                        continue;
                    }
                    visited_gen[st] = current_gen;
                    match &self.states[st] {
                        NfaState::Match => {
                            if stop_on_first_match {
                                return Some((start_byte, byte_idx));
                            }
                            best_match = match best_match {
                                None => Some((start_byte, byte_idx)),
                                Some((b_start, b_end))
                                    if start_byte < b_start
                                        || (start_byte == b_start && byte_idx > b_end) =>
                                {
                                    Some((start_byte, byte_idx))
                                }
                                existing => existing,
                            };
                        }
                        NfaState::Jump(target) => {
                            stack.push(*target);
                        }
                        NfaState::Split(first, second) => {
                            stack.push(*second);
                            stack.push(*first);
                        }
                        NfaState::AnchorStart(target) => {
                            if at_line_start {
                                stack.push(*target);
                            }
                        }
                        NfaState::AnchorEnd(target) => {
                            if at_line_end {
                                stack.push(*target);
                            }
                        }
                        NfaState::Consume(_, _) => {
                            active.push((st, start_byte));
                        }
                    }
                }
            }

            let Some((_, ch)) = cur_char else {
                break;
            };
            char_iter.next();

            next_seeds.clear();
            for &(st, start_byte) in &active {
                if let Some((best_start, _)) = best_match
                    && start_byte > best_start
                {
                    continue;
                }
                if let NfaState::Consume(matcher, target) = &self.states[st]
                    && matcher.matches(ch, self.case_insensitive)
                {
                    next_seeds.push((*target, start_byte));
                }
            }

            std::mem::swap(&mut seeds, &mut next_seeds);
            byte_idx += ch.len_utf8();

            if best_match.is_some() && seeds.is_empty() {
                break;
            }
        }

        best_match
    }
}

// ============================================================================
// 2. Glob Matcher (`glob_matches`)
// ============================================================================

const MAX_BRACE_EXPANSIONS: usize = 256;

/// Matches a relative path against a glob pattern.
///
/// Normalizes `\` to `/`, supports `*` (within segment), `?` (single non-`/` char),
/// `**` (zero or more path segments), and `{a,b,c}` brace expansion.
/// If a pattern has no `/`, it also matches against the path's basename.
#[must_use]
pub fn glob_matches(pattern: &str, rel_path: &str) -> bool {
    let norm_pat = normalize_slashes(pattern);
    let norm_path = normalize_slashes(rel_path);
    let trimmed_path = norm_path.trim_start_matches("./");
    let basename = trimmed_path.rsplit('/').next().unwrap_or(trimmed_path);

    let expanded = expand_braces(&norm_pat);
    for pat in expanded {
        if glob_matches_full(&pat, trimmed_path) {
            return true;
        }
        if !pat.contains('/') && glob_matches_full(&pat, basename) {
            return true;
        }
    }
    false
}

fn normalize_slashes(s: &str) -> String {
    if s.contains('\\') {
        s.replace('\\', "/")
    } else {
        s.to_string()
    }
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let mut results = vec![pattern.to_string()];
    let mut i = 0;

    while i < results.len() {
        let current = results[i].clone();
        if let Some((open, close, parts)) = find_first_brace_group(&current) {
            let prefix = &current[..open];
            let suffix = &current[close + 1..];
            if results.len() - 1 + parts.len() > MAX_BRACE_EXPANSIONS {
                i += 1;
                continue;
            }
            results.remove(i);
            for (offset, part) in parts.into_iter().enumerate() {
                let mut combined = String::with_capacity(prefix.len() + part.len() + suffix.len());
                combined.push_str(prefix);
                combined.push_str(&part);
                combined.push_str(suffix);
                results.insert(i + offset, combined);
            }
        } else {
            i += 1;
        }
    }

    results
}

fn find_first_brace_group(s: &str) -> Option<(usize, usize, Vec<String>)> {
    let bytes = s.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'{' {
            let open = idx;
            let mut depth = 0usize;
            let mut part_start = open + 1;
            let mut parts = Vec::new();
            let mut j = open;
            while j < bytes.len() {
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            parts.push(s[part_start..j].to_string());
                            if parts.len() > 1 {
                                return Some((open, j, parts));
                            }
                            break;
                        }
                    }
                    b',' if depth == 1 => {
                        parts.push(s[part_start..j].to_string());
                        part_start = j + 1;
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        idx += 1;
    }
    None
}

fn glob_matches_full(pattern: &str, path: &str) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect()
    };

    let m = pat_segs.len();
    let n = path_segs.len();
    let mut dp = vec![false; n + 1];
    let mut next_dp = vec![false; n + 1];
    dp[0] = true;

    for &pat_seg in &pat_segs {
        next_dp.fill(false);
        if pat_seg == "**" {
            let mut any_prev = false;
            for j in 0..=n {
                if dp[j] {
                    any_prev = true;
                }
                next_dp[j] = any_prev;
            }
        } else {
            for j in 0..n {
                if dp[j] && segment_matches(pat_seg, path_segs[j]) {
                    next_dp[j + 1] = true;
                }
            }
        }
        std::mem::swap(&mut dp, &mut next_dp);
    }

    let _ = m;
    dp[n]
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

// ============================================================================
// 3. `.gitignore` Stack (`GitIgnoreStack`)
// ============================================================================

/// Hierarchical `.gitignore` rule stack supporting root and nested `.gitignore` files.
#[derive(Debug, Clone, Default)]
pub struct GitIgnoreStack {
    rules: Vec<GitIgnoreRule>,
}

#[derive(Debug, Clone)]
struct GitIgnoreRule {
    base_dir: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

impl GitIgnoreStack {
    /// Creates a stack and loads `<root>/.gitignore` if present.
    #[must_use]
    pub fn load_for_root(root: &Path) -> Self {
        let mut stack = Self::default();
        stack.push_dir(root, root);
        stack
    }

    /// Loads `<dir>/.gitignore` if present and appends its rules scoped to `dir` relative to `root`.
    pub fn push_dir(&mut self, root: &Path, dir: &Path) {
        let gitignore_path = dir.join(".gitignore");
        let Ok(content) = fs::read_to_string(&gitignore_path) else {
            return;
        };

        let base_dir = match dir.strip_prefix(root) {
            Ok(rel) => normalize_slashes(&rel.to_string_lossy())
                .trim_matches('/')
                .to_string(),
            Err(_) => String::new(),
        };

        for line in content.lines() {
            if let Some(rule) = parse_gitignore_line(&base_dir, line) {
                self.rules.push(rule);
            }
        }
    }

    /// Returns the number of active rules currently loaded in the stack.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Truncates the stack back to a previously recorded [`Self::rule_count`].
    pub fn truncate_rules(&mut self, len: usize) {
        self.rules.truncate(len);
    }

    /// Returns `true` if `rel_path` (relative to the repository root) should be ignored.
    #[must_use]
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        let norm = normalize_slashes(rel_path);
        let trimmed = norm.trim_start_matches("./").trim_matches('/');
        if trimmed.is_empty() {
            return false;
        }

        // Always ignore `.git` directory and anything inside `.git/...`.
        if trimmed.split('/').any(|seg| seg == ".git") {
            return true;
        }

        let mut ignored = false;
        for rule in &self.rules {
            if rule_matches(rule, trimmed, is_dir) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

fn parse_gitignore_line(base_dir: &str, raw_line: &str) -> Option<GitIgnoreRule> {
    let line = strip_trailing_unescaped_whitespace(raw_line.trim_end_matches('\r'));
    if line.is_empty() {
        return None;
    }

    if line.starts_with('#') {
        return None;
    }

    let (negated, rest) = if let Some(stripped) = line.strip_prefix('!') {
        (true, stripped)
    } else {
        (false, line.as_str())
    };

    if rest.is_empty() {
        return None;
    }

    let unescaped = unescape_gitignore_prefix(rest);
    let dir_only = unescaped.ends_with('/');
    let without_trailing = if dir_only {
        unescaped.trim_end_matches('/')
    } else {
        unescaped.as_str()
    };

    if without_trailing.is_empty() {
        return None;
    }

    let anchored = without_trailing.contains('/');
    let pattern = without_trailing.trim_start_matches('/').to_string();
    if pattern.is_empty() {
        return None;
    }

    Some(GitIgnoreRule {
        base_dir: base_dir.to_string(),
        pattern,
        negated,
        dir_only,
        anchored,
    })
}

fn strip_trailing_unescaped_whitespace(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut end = chars.len();

    while end > 0 && (chars[end - 1] == ' ' || chars[end - 1] == '\t') {
        let mut backslashes = 0usize;
        let mut k = end - 1;
        while k > 0 && chars[k - 1] == '\\' {
            backslashes += 1;
            k -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }

    // Unescape `\ ` and `\t` escapes while preserving other characters.
    let mut out = String::with_capacity(end);
    let mut i = 0;
    while i < end {
        if chars[i] == '\\' && i + 1 < end && (chars[i + 1] == ' ' || chars[i + 1] == '\t') {
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn unescape_gitignore_prefix(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\#") {
        format!("#{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\!") {
        format!("!{rest}")
    } else {
        s.to_string()
    }
}

fn rule_matches(rule: &GitIgnoreRule, rel_path: &str, is_dir: bool) -> bool {
    let local_path = if rule.base_dir.is_empty() {
        rel_path
    } else if let Some(rest) = rel_path.strip_prefix(&rule.base_dir) {
        if let Some(sub) = rest.strip_prefix('/') {
            sub
        } else {
            return false;
        }
    } else {
        return false;
    };

    if local_path.is_empty() {
        return false;
    }

    // Check strict target match first.
    let self_matches = if rule.dir_only && !is_dir {
        false
    } else {
        match_local_pattern(rule, local_path)
    };
    if self_matches {
        return true;
    }

    // For non-negated rules, if any ancestor directory of `local_path` matches,
    // the file inside that ignored directory is also ignored.
    if !rule.negated {
        let mut search = local_path;
        while let Some(slash_idx) = search.rfind('/') {
            let ancestor = &search[..slash_idx];
            if match_local_pattern(rule, ancestor) {
                return true;
            }
            search = ancestor;
        }
    }

    false
}

fn match_local_pattern(rule: &GitIgnoreRule, candidate: &str) -> bool {
    if rule.anchored {
        let expanded = expand_braces(&rule.pattern);
        expanded.iter().any(|p| glob_matches_full(p, candidate))
    } else {
        glob_matches(&rule.pattern, candidate)
    }
}

// ============================================================================
// 4. Multi-Hunk LCS Unified Diff (`build_multi_hunk_unified_diff`)
// ============================================================================

const MAX_LCS_CELLS: usize = 400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

/// Builds a multi-hunk unified diff between `old_text` and `new_text`.
///
/// Returns an empty string if `old_text == new_text`.
/// Uses exact LCS diff when the changed-region line product is within bounds
/// (`<= 400_000`), falling back to a common-prefix/common-suffix single hunk
/// for very large files so memory remains bounded.
#[must_use]
pub fn build_multi_hunk_unified_diff(
    path: &str,
    old_text: &str,
    new_text: &str,
    context_lines: usize,
) -> String {
    if old_text == new_text {
        return String::new();
    }

    let old_lines: Vec<&str> = split_diff_lines(old_text);
    let new_lines: Vec<&str> = split_diff_lines(new_text);

    let ops = compute_diff_ops(&old_lines, &new_lines);
    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            DiffOp::Equal(_, _) => None,
            DiffOp::Delete(_) | DiffOp::Insert(_) => Some(idx),
        })
        .collect();

    if changed_indices.is_empty() {
        return String::new();
    }

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for &idx in &changed_indices {
        let start = idx.saturating_sub(context_lines);
        let end = (idx + context_lines).min(ops.len() - 1);
        if let Some(last) = hunks.last_mut()
            && start <= last.1 + 1
        {
            last.1 = last.1.max(end);
        } else {
            hunks.push((start, end));
        }
    }

    let mut out = String::new();
    let _ = writeln!(out, "--- a/{path}");
    let _ = writeln!(out, "+++ b/{path}");

    for (start_op, end_op) in hunks {
        let (old_start, old_len, new_start, new_len) = compute_hunk_header(&ops, start_op, end_op);
        let _ = writeln!(out, "@@ -{old_start},{old_len} +{new_start},{new_len} @@");
        for op in &ops[start_op..=end_op] {
            match *op {
                DiffOp::Equal(oi, _) => {
                    let _ = writeln!(out, " {}", old_lines[oi]);
                }
                DiffOp::Delete(oi) => {
                    let _ = writeln!(out, "-{}", old_lines[oi]);
                }
                DiffOp::Insert(ni) => {
                    let _ = writeln!(out, "+{}", new_lines[ni]);
                }
            }
        }
    }

    out
}

fn split_diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.lines().collect()
    }
}

fn compute_diff_ops(old_lines: &[&str], new_lines: &[&str]) -> Vec<DiffOp> {
    let old_total = old_lines.len();
    let new_total = new_lines.len();

    let mut prefix = 0usize;
    while prefix < old_total && prefix < new_total && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_total - prefix)
        && suffix < (new_total - prefix)
        && old_lines[old_total - 1 - suffix] == new_lines[new_total - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_total - suffix;
    let new_mid_end = new_total - suffix;
    let m = old_mid_end - prefix;
    let n = new_mid_end - prefix;

    let mut ops = Vec::with_capacity(old_total.max(new_total));
    for i in 0..prefix {
        ops.push(DiffOp::Equal(i, i));
    }

    if m == 0 {
        for j in prefix..new_mid_end {
            ops.push(DiffOp::Insert(j));
        }
    } else if n == 0 {
        for i in prefix..old_mid_end {
            ops.push(DiffOp::Delete(i));
        }
    } else if m.saturating_mul(n) <= MAX_LCS_CELLS {
        compute_lcs_mid_ops(
            &old_lines[prefix..old_mid_end],
            &new_lines[prefix..new_mid_end],
            prefix,
            prefix,
            &mut ops,
        );
    } else {
        // Bounded memory fallback: single hunk over the differing middle region.
        for i in prefix..old_mid_end {
            ops.push(DiffOp::Delete(i));
        }
        for j in prefix..new_mid_end {
            ops.push(DiffOp::Insert(j));
        }
    }

    for k in 0..suffix {
        ops.push(DiffOp::Equal(old_mid_end + k, new_mid_end + k));
    }

    ops
}

fn compute_lcs_mid_ops(
    old_mid: &[&str],
    new_mid: &[&str],
    old_offset: usize,
    new_offset: usize,
    ops: &mut Vec<DiffOp>,
) {
    let m = old_mid.len();
    let n = new_mid.len();
    let cols = n + 1;
    let mut table = vec![0u32; (m + 1) * cols];

    for i in (0..m).rev() {
        for j in (0..n).rev() {
            table[i * cols + j] = if old_mid[i] == new_mid[j] {
                table[(i + 1) * cols + (j + 1)] + 1
            } else {
                table[(i + 1) * cols + j].max(table[i * cols + (j + 1)])
            };
        }
    }

    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if old_mid[i] == new_mid[j] {
            ops.push(DiffOp::Equal(old_offset + i, new_offset + j));
            i += 1;
            j += 1;
        } else if table[(i + 1) * cols + j] >= table[i * cols + (j + 1)] {
            ops.push(DiffOp::Delete(old_offset + i));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new_offset + j));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete(old_offset + i));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert(new_offset + j));
        j += 1;
    }
}

fn compute_hunk_header(
    ops: &[DiffOp],
    start_op: usize,
    end_op: usize,
) -> (usize, usize, usize, usize) {
    let mut old_before = 0usize;
    let mut new_before = 0usize;
    for op in &ops[..start_op] {
        match op {
            DiffOp::Equal(_, _) => {
                old_before += 1;
                new_before += 1;
            }
            DiffOp::Delete(_) => old_before += 1,
            DiffOp::Insert(_) => new_before += 1,
        }
    }

    let mut old_len = 0usize;
    let mut new_len = 0usize;
    let mut first_old: Option<usize> = None;
    let mut first_new: Option<usize> = None;

    for op in &ops[start_op..=end_op] {
        match *op {
            DiffOp::Equal(oi, ni) => {
                if first_old.is_none() {
                    first_old = Some(oi);
                }
                if first_new.is_none() {
                    first_new = Some(ni);
                }
                old_len += 1;
                new_len += 1;
            }
            DiffOp::Delete(oi) => {
                if first_old.is_none() {
                    first_old = Some(oi);
                }
                old_len += 1;
            }
            DiffOp::Insert(ni) => {
                if first_new.is_none() {
                    first_new = Some(ni);
                }
                new_len += 1;
            }
        }
    }

    let old_start = match first_old {
        Some(oi) => oi + 1,
        None => old_before,
    };
    let new_start = match first_new {
        Some(ni) => ni + 1,
        None => new_before,
    };

    (old_start, old_len, new_start, new_len)
}

// ============================================================================
// 5. Atomic Multi-Hunk Replacement (`apply_multi_replace`)
// ============================================================================

const LINE_HINT_TOLERANCE: usize = 5;
const CLOSEST_SNIPPET_CONTEXT_LINES: usize = 5;
const MAX_CLOSEST_WINDOWS: usize = 5_000;
const MAX_SNIPPET_LINE_CHARS: usize = 160;
const MAX_REPORTED_MATCH_LOCATIONS: usize = 12;

/// Detected or requested newline convention for a text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEnding {
    Lf,
    CrLf,
}

/// A single atomic search-and-replace hunk within a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceHunk {
    pub old_str: String,
    pub new_str: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_occurrences: Option<usize>,
    #[serde(default)]
    pub replace_all: bool,
}

/// Outcome of validating and applying a batch of [`ReplaceHunk`] entries in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiReplaceResult {
    pub new_text: String,
    pub applied_replacements: usize,
    pub line_ending: LineEnding,
    pub normalized_indent_matches: usize,
    /// 1-based inclusive `(start_line, end_line)` spans in `new_text` for each applied edit.
    pub edited_ranges: Vec<(usize, usize)>,
}

/// Formats a compact line-numbered context preview around `edited_ranges` (capped at `max_bytes`).
#[must_use]
pub fn format_edited_context_preview(
    new_text: &str,
    edited_ranges: &[(usize, usize)],
    context_lines: usize,
    max_bytes: usize,
) -> String {
    if edited_ranges.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let lf = normalize_to_lf(new_text);
    let lines: Vec<&str> = if lf.is_empty() {
        Vec::new()
    } else {
        lf.lines().collect()
    };
    let total_lines = lines.len();
    if total_lines == 0 {
        return "(file is empty)".to_string();
    }

    let mut windows: Vec<(usize, usize)> = edited_ranges
        .iter()
        .map(|&(s, e)| {
            let lo = s
                .max(1)
                .saturating_sub(context_lines)
                .max(1)
                .min(total_lines);
            let hi = e
                .max(s)
                .saturating_add(context_lines)
                .min(total_lines)
                .max(lo);
            (lo, hi)
        })
        .collect();
    windows.sort_unstable();

    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(windows.len());
    for (lo, hi) in windows {
        if let Some(last) = merged.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }

    let mut parts = Vec::new();
    for (idx, &(lo, hi)) in merged.iter().enumerate() {
        if idx > 0 {
            parts.push("---".to_string());
        }
        for line_no in lo..=hi {
            parts.push(format!("L{line_no}: {}", lines[line_no - 1]));
        }
    }
    let rendered = parts.join("\n");
    if rendered.len() <= max_bytes {
        return rendered;
    }
    let min_start = edited_ranges
        .iter()
        .map(|&(s, _)| s.max(1))
        .min()
        .unwrap_or(1)
        .min(total_lines);
    let max_end = edited_ranges
        .iter()
        .map(|&(_, e)| e.max(1))
        .max()
        .unwrap_or(min_start)
        .min(total_lines)
        .max(min_start);
    let folded =
        format!("... [context folded; edited L{min_start}..=L{max_end} of {total_lines} lines]");
    if folded.len() <= max_bytes {
        folded
    } else {
        let mut end = max_bytes;
        while end > 0 && !folded.is_char_boundary(end) {
            end -= 1;
        }
        folded[..end].to_string()
    }
}

/// Detects whether `text` predominantly uses `\r\n` (CRLF) or `\n` (LF) line endings.
#[must_use]
pub fn detect_line_ending(text: &str) -> LineEnding {
    let bytes = text.as_bytes();
    let mut crlf = 0usize;
    let mut lf_only = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if idx > 0 && bytes[idx - 1] == b'\r' {
                crlf += 1;
            } else {
                lf_only += 1;
            }
        }
    }
    if crlf > 0 && crlf >= lf_only {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    }
}

/// Normalizes `\r\n` sequences to `\n`.
#[must_use]
pub fn normalize_to_lf(text: &str) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    }
}

/// Applies the requested [`LineEnding`] uniformly across `text`.
#[must_use]
pub fn apply_line_ending(text: &str, ending: LineEnding) -> String {
    let lf = normalize_to_lf(text);
    match ending {
        LineEnding::Lf => lf,
        LineEnding::CrLf => lf.replace('\n', "\r\n"),
    }
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn byte_to_line_1(line_starts: &[usize], byte_offset: usize) -> usize {
    line_starts.partition_point(|&start| start <= byte_offset)
}

fn truncate_snippet_line(line: &str) -> String {
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(MAX_SNIPPET_LINE_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn format_line_window(lines: &[&str], start_1: usize, end_1: usize) -> String {
    if lines.is_empty() {
        return "(file is empty)".to_string();
    }
    let lo = start_1.max(1).min(lines.len());
    let hi = end_1.max(lo).min(lines.len());
    let mut out = Vec::with_capacity(hi - lo + 1);
    for line_no in lo..=hi {
        out.push(format!(
            "L{line_no}: {}",
            truncate_snippet_line(lines[line_no - 1])
        ));
    }
    out.join("\n")
}

fn format_match_locations(matches: &[(usize, usize, usize, usize)], lines: &[&str]) -> String {
    let shown = matches.len().min(MAX_REPORTED_MATCH_LOCATIONS);
    let mut parts = Vec::with_capacity(shown + 1);
    for &(_, _, start_line, end_line) in &matches[..shown] {
        let preview = lines
            .get(start_line.saturating_sub(1))
            .map(|l| truncate_snippet_line(l.trim()))
            .unwrap_or_default();
        if start_line == end_line {
            parts.push(format!("L{start_line}: {preview}"));
        } else {
            parts.push(format!("L{start_line}..L{end_line}: {preview}"));
        }
    }
    if matches.len() > shown {
        parts.push(format!("... ({} more matches)", matches.len() - shown));
    }
    parts.join("\n")
}

fn tokenize_words(s: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

fn char_bigrams(s: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = s
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .take(512)
        .collect();
    let mut out = HashSet::new();
    for pair in chars.windows(2) {
        out.insert((pair[0], pair[1]));
    }
    out
}

fn jaccard_score<T: Eq + std::hash::Hash>(a: &HashSet<T>, b: &HashSet<T>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.len() + b.len() - a.intersection(b).count();
    if union == 0 {
        0.0
    } else {
        inter / (union as f64)
    }
}

struct ClosestSnippet {
    best_start_1: usize,
    best_end_1: usize,
    ctx_start_1: usize,
    ctx_end_1: usize,
    snippet: String,
}

impl ClosestSnippet {
    fn format_hint(&self) -> String {
        format!(
            "Closest match hint: L{}..=L{} (showing ±{CLOSEST_SNIPPET_CONTEXT_LINES} lines L{}..=L{}; retry with start_line={}, end_line={}):\n{}",
            self.best_start_1,
            self.best_end_1,
            self.ctx_start_1,
            self.ctx_end_1,
            self.best_start_1,
            self.best_end_1,
            self.snippet
        )
    }
}

fn find_closest_snippet(lines: &[&str], target: &str, line_hint: Option<usize>) -> ClosestSnippet {
    if lines.is_empty() {
        return ClosestSnippet {
            best_start_1: 1,
            best_end_1: 1,
            ctx_start_1: 1,
            ctx_end_1: 1,
            snippet: "(file is empty)".to_string(),
        };
    }

    let target_line_count = target.lines().count().clamp(1, 12);
    let win_size = target_line_count.min(lines.len());
    let max_start = lines.len() - win_size;
    let target_tokens = tokenize_words(target);
    let target_bigrams = char_bigrams(target);

    let (scan_lo, scan_hi) = if max_start < MAX_CLOSEST_WINDOWS {
        (0, max_start)
    } else if let Some(hint) = line_hint {
        let center = hint.saturating_sub(1).min(max_start);
        let half = MAX_CLOSEST_WINDOWS / 2;
        let lo = center.saturating_sub(half);
        let hi = (lo + MAX_CLOSEST_WINDOWS - 1).min(max_start);
        (lo, hi)
    } else {
        (0, MAX_CLOSEST_WINDOWS - 1)
    };

    let mut best_start = scan_lo;
    let mut best_score = -1.0f64;

    for start in scan_lo..=scan_hi {
        let window_text = lines[start..start + win_size].join("\n");
        let win_tokens = tokenize_words(&window_text);
        let win_bigrams = char_bigrams(&window_text);
        let tok_sim = jaccard_score(&target_tokens, &win_tokens);
        let bg_sim = jaccard_score(&target_bigrams, &win_bigrams);
        let prox_bonus = if let Some(hint) = line_hint {
            let dist = (start + 1).abs_diff(hint) as f64;
            0.08 / (1.0 + dist * 0.1)
        } else {
            0.0
        };
        let score = 0.55 * tok_sim + 0.45 * bg_sim + prox_bonus;
        if score > best_score {
            best_score = score;
            best_start = start;
        }
    }

    let best_start_1 = best_start + 1;
    let best_end_1 = (best_start + win_size).min(lines.len());
    let ctx_start_1 = best_start_1
        .saturating_sub(CLOSEST_SNIPPET_CONTEXT_LINES)
        .max(1);
    let ctx_end_1 = (best_end_1 + CLOSEST_SNIPPET_CONTEXT_LINES).min(lines.len());
    ClosestSnippet {
        best_start_1,
        best_end_1,
        ctx_start_1,
        ctx_end_1,
        snippet: format_line_window(lines, ctx_start_1, ctx_end_1),
    }
}

fn split_leading_ws(line: &str) -> (&str, &str) {
    let split = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    (&line[..split], &line[split..])
}

fn trim_trailing_horiz_ws(line: &str) -> &str {
    line.trim_end_matches([' ', '\t'])
}

fn longest_common_ws_prefix<'a>(indents: &[&'a str]) -> &'a str {
    let Some(first) = indents.first() else {
        return "";
    };
    let mut prefix_len = first.len();
    for ind in &indents[1..] {
        let mut common = 0usize;
        let max_len = prefix_len.min(ind.len());
        let fb = first.as_bytes();
        let ib = ind.as_bytes();
        while common < max_len && fb[common] == ib[common] {
            common += 1;
        }
        prefix_len = common;
    }
    &first[..prefix_len]
}

fn reindent_replacement(lf_new: &str, old_common: &str, file_common: &str) -> String {
    if old_common == file_common {
        return lf_new.to_string();
    }
    let had_trailing_nl = lf_new.ends_with('\n');
    let body = if had_trailing_nl {
        &lf_new[..lf_new.len() - 1]
    } else {
        lf_new
    };
    if body.is_empty() {
        return lf_new.to_string();
    }

    let mut out_lines = Vec::new();
    for line in body.split('\n') {
        if trim_trailing_horiz_ws(line).is_empty() {
            out_lines.push(String::new());
            continue;
        }
        let stripped = if let Some(rest) = line.strip_prefix(old_common) {
            rest
        } else {
            let common = longest_common_ws_prefix(&[line, old_common]).len();
            &line[common..]
        };
        out_lines.push(format!("{file_common}{stripped}"));
    }

    let mut joined = out_lines.join("\n");
    if had_trailing_nl {
        joined.push('\n');
    }
    joined
}

struct NormalizedCandidate {
    start_byte: usize,
    end_byte: usize,
    start_line: usize,
    end_line: usize,
    old_common: String,
    file_common: String,
}

fn find_normalized_indent_matches(
    lf_text: &str,
    lf_lines: &[&str],
    line_starts: &[usize],
    lf_old: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Vec<NormalizedCandidate> {
    if !lf_old.chars().any(|c| !c.is_whitespace()) {
        return Vec::new();
    }
    let had_trailing_nl = lf_old.ends_with('\n');
    let old_body = if had_trailing_nl {
        &lf_old[..lf_old.len() - 1]
    } else {
        lf_old
    };
    let old_lines: Vec<&str> = old_body.split('\n').collect();
    if old_lines.is_empty() || old_lines.len() > lf_lines.len() {
        return Vec::new();
    }

    let old_trimmed: Vec<&str> = old_lines
        .iter()
        .map(|l| trim_trailing_horiz_ws(l))
        .collect();
    let old_parsed: Vec<Option<(&str, &str)>> = old_trimmed
        .iter()
        .map(|l| {
            if l.is_empty() {
                None
            } else {
                Some(split_leading_ws(l))
            }
        })
        .collect();
    let old_indents: Vec<&str> = old_parsed
        .iter()
        .filter_map(|p| p.map(|(i, _)| i))
        .collect();
    if old_indents.is_empty() {
        return Vec::new();
    }
    let old_common = longest_common_ws_prefix(&old_indents);

    let max_start = lf_lines.len() - old_lines.len();
    let mut matches = Vec::new();

    for i in 0..=max_start {
        let cand_start_1 = i + 1;
        let cand_end_1 = i + old_lines.len();
        let in_scope = match (start_line, end_line) {
            (Some(s), Some(e)) => cand_start_1 >= s && cand_end_1 <= e,
            (Some(s), None) => cand_start_1.abs_diff(s) <= LINE_HINT_TOLERANCE,
            (None, Some(e)) => cand_end_1 <= e,
            (None, None) => true,
        };
        if !in_scope {
            continue;
        }

        let mut body_ok = true;
        let mut file_indents: Vec<&str> = Vec::with_capacity(old_indents.len());
        let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(old_indents.len());

        for offset in 0..old_lines.len() {
            let f_trimmed = trim_trailing_horiz_ws(lf_lines[i + offset]);
            match old_parsed[offset] {
                None => {
                    if !f_trimmed.is_empty() {
                        body_ok = false;
                        break;
                    }
                }
                Some((o_ind, o_code)) => {
                    if f_trimmed.is_empty() {
                        body_ok = false;
                        break;
                    }
                    let (f_ind, f_code) = split_leading_ws(f_trimmed);
                    if f_code != o_code {
                        body_ok = false;
                        break;
                    }
                    file_indents.push(f_ind);
                    pairs.push((o_ind, f_ind));
                }
            }
        }
        if !body_ok {
            continue;
        }

        let file_common = longest_common_ws_prefix(&file_indents);
        let rel_ok = pairs
            .iter()
            .all(|(o_ind, f_ind)| o_ind[old_common.len()..] == f_ind[file_common.len()..]);
        if !rel_ok {
            continue;
        }

        let start_byte = line_starts[i];
        let last_line_idx = i + old_lines.len() - 1;
        let mut end_byte = line_starts[last_line_idx] + lf_lines[last_line_idx].len();
        if had_trailing_nl && end_byte < lf_text.len() && lf_text.as_bytes()[end_byte] == b'\n' {
            end_byte += 1;
        }

        matches.push(NormalizedCandidate {
            start_byte,
            end_byte,
            start_line: cand_start_1,
            end_line: cand_end_1,
            old_common: old_common.to_string(),
            file_common: file_common.to_string(),
        });
    }

    matches
}

/// Validates and applies a batch of search-and-replace hunks atomically in memory.
///
/// Preserves the file's original line-ending convention (`\r\n` or `\n`).
/// Rejects the entire batch on any missing, ambiguous, count-mismatched, out-of-window,
/// or overlapping hunk, returning contextual line numbers and closest snippets to aid
/// single-turn recovery.
pub fn apply_multi_replace(
    path: &str,
    original_text: &str,
    hunks: &[ReplaceHunk],
) -> Result<MultiReplaceResult, String> {
    if hunks.is_empty() {
        return Err("replacement batch must not be empty".to_string());
    }

    let line_ending = detect_line_ending(original_text);
    let lf_text = normalize_to_lf(original_text);
    let line_starts = compute_line_starts(&lf_text);
    let lf_lines: Vec<&str> = if lf_text.is_empty() {
        Vec::new()
    } else {
        lf_text.split('\n').collect()
    };

    let mut resolved_spans: Vec<(usize, usize, String, usize)> = Vec::new();
    let mut normalized_indent_matches = 0usize;

    for (idx, hunk) in hunks.iter().enumerate() {
        if hunk.old_str.is_empty() {
            return Err(format!("hunk[{idx}]: 'old_str' must not be empty"));
        }
        if hunk.expected_occurrences == Some(0) {
            return Err(format!("hunk[{idx}]: 'expected_occurrences' must be >= 1"));
        }
        if hunk.start_line == Some(0) {
            return Err(format!("hunk[{idx}]: 'start_line' must be >= 1"));
        }
        if hunk.end_line == Some(0) {
            return Err(format!("hunk[{idx}]: 'end_line' must be >= 1"));
        }
        if let (Some(s), Some(e)) = (hunk.start_line, hunk.end_line)
            && e < s
        {
            return Err(format!(
                "hunk[{idx}]: 'end_line' ({e}) must be >= 'start_line' ({s})"
            ));
        }

        let lf_old = normalize_to_lf(&hunk.old_str);
        let lf_new = normalize_to_lf(&hunk.new_str);
        let allow_normalized_fallback =
            !hunk.replace_all && hunk.expected_occurrences.is_none_or(|n| n == 1);

        let all_matches: Vec<(usize, usize, usize, usize)> = lf_text
            .match_indices(&lf_old)
            .map(|(start_byte, _)| {
                let end_byte = start_byte + lf_old.len();
                let start_line = byte_to_line_1(&line_starts, start_byte);
                let end_line =
                    byte_to_line_1(&line_starts, end_byte.saturating_sub(1).max(start_byte));
                (start_byte, end_byte, start_line, end_line)
            })
            .collect();

        let try_normalized = |s_opt: Option<usize>,
                              e_opt: Option<usize>|
         -> Result<Option<(usize, usize, String)>, String> {
            if !allow_normalized_fallback {
                return Ok(None);
            }
            let cands = find_normalized_indent_matches(
                &lf_text,
                &lf_lines,
                &line_starts,
                &lf_old,
                s_opt,
                e_opt,
            );
            match cands.len() {
                0 => Ok(None),
                1 => {
                    let c = &cands[0];
                    let reindented = reindent_replacement(&lf_new, &c.old_common, &c.file_common);
                    Ok(Some((c.start_byte, c.end_byte, reindented)))
                }
                n => {
                    let locs: Vec<(usize, usize, usize, usize)> = cands
                        .iter()
                        .map(|c| (c.start_byte, c.end_byte, c.start_line, c.end_line))
                        .collect();
                    Err(format!(
                        "hunk[{idx}]: 'old_str' matched {n} times after whitespace/indent normalization in '{path}'; provide more context or start_line/end_line:\n{}",
                        format_match_locations(&locs, &lf_lines)
                    ))
                }
            }
        };

        let selected: Vec<(usize, usize, usize, usize)> = match (hunk.start_line, hunk.end_line) {
            (Some(s), Some(e)) => {
                let in_win: Vec<_> = all_matches
                    .iter()
                    .copied()
                    .filter(|&(_, _, ml_start, ml_end)| ml_start >= s && ml_end <= e)
                    .collect();
                if in_win.is_empty() {
                    if let Some((sb, eb, rep)) = try_normalized(Some(s), Some(e))? {
                        normalized_indent_matches += 1;
                        resolved_spans.push((sb, eb, rep, idx));
                        continue;
                    }
                    let window = format_line_window(&lf_lines, s, e);
                    let mut msg = format!(
                        "hunk[{idx}]: 'old_str' not found in lines L{s}..=L{e} of '{path}'."
                    );
                    if !all_matches.is_empty() {
                        let _ = write!(
                            msg,
                            "\nFound {} occurrence(s) outside window:\n{}",
                            all_matches.len(),
                            format_match_locations(&all_matches, &lf_lines)
                        );
                    }
                    let _ = write!(msg, "\nLines L{s}..=L{e}:\n{window}");
                    if all_matches.is_empty() {
                        let closest = find_closest_snippet(&lf_lines, &lf_old, Some(s));
                        let _ = write!(msg, "\n{}", closest.format_hint());
                    }
                    return Err(msg);
                }
                in_win
            }
            (Some(s), None) => {
                let multi_mode = hunk.expected_occurrences.is_some_and(|n| n > 1)
                    || (hunk.expected_occurrences.is_none() && hunk.replace_all);
                if multi_mode {
                    let from_line: Vec<_> = all_matches
                        .iter()
                        .copied()
                        .filter(|&(_, _, ml_start, _)| ml_start >= s)
                        .collect();
                    if from_line.is_empty() {
                        let closest = find_closest_snippet(&lf_lines, &lf_old, Some(s));
                        let mut msg = format!(
                            "hunk[{idx}]: 'old_str' not found at or after line L{s} in '{path}'."
                        );
                        if !all_matches.is_empty() {
                            let _ = write!(
                                msg,
                                "\nFound {} occurrence(s) earlier in file:\n{}",
                                all_matches.len(),
                                format_match_locations(&all_matches, &lf_lines)
                            );
                        }
                        let _ = write!(msg, "\n{}", closest.format_hint());
                        return Err(msg);
                    }
                    from_line
                } else {
                    let near: Vec<_> = all_matches
                        .iter()
                        .copied()
                        .filter(|&(_, _, ml_start, _)| ml_start.abs_diff(s) <= LINE_HINT_TOLERANCE)
                        .collect();
                    if near.is_empty() {
                        if let Some((sb, eb, rep)) = try_normalized(Some(s), None)? {
                            normalized_indent_matches += 1;
                            resolved_spans.push((sb, eb, rep, idx));
                            continue;
                        }
                        let closest = find_closest_snippet(&lf_lines, &lf_old, Some(s));
                        let mut msg = format!(
                            "hunk[{idx}]: 'old_str' not found near line L{s} (+/-{LINE_HINT_TOLERANCE}) in '{path}'."
                        );
                        if !all_matches.is_empty() {
                            let _ = write!(
                                msg,
                                "\nFound {} occurrence(s) elsewhere:\n{}",
                                all_matches.len(),
                                format_match_locations(&all_matches, &lf_lines)
                            );
                        }
                        let _ = write!(msg, "\n{}", closest.format_hint());
                        return Err(msg);
                    }
                    if near.len() > 1 {
                        let exact: Vec<_> = near
                            .iter()
                            .copied()
                            .filter(|&(_, _, ml_start, _)| ml_start == s)
                            .collect();
                        if exact.len() == 1 { exact } else { near }
                    } else {
                        near
                    }
                }
            }
            (None, Some(e)) => {
                let before: Vec<_> = all_matches
                    .iter()
                    .copied()
                    .filter(|&(_, _, _, ml_end)| ml_end <= e)
                    .collect();
                if before.is_empty() {
                    if let Some((sb, eb, rep)) = try_normalized(None, Some(e))? {
                        normalized_indent_matches += 1;
                        resolved_spans.push((sb, eb, rep, idx));
                        continue;
                    }
                    let closest = find_closest_snippet(&lf_lines, &lf_old, Some(e));
                    let mut msg = format!(
                        "hunk[{idx}]: 'old_str' not found at or before line L{e} in '{path}'."
                    );
                    if !all_matches.is_empty() {
                        let _ = write!(
                            msg,
                            "\nFound {} occurrence(s) after line L{e}:\n{}",
                            all_matches.len(),
                            format_match_locations(&all_matches, &lf_lines)
                        );
                    }
                    let _ = write!(msg, "\n{}", closest.format_hint());
                    return Err(msg);
                }
                before
            }
            (None, None) => {
                if all_matches.is_empty()
                    && let Some((sb, eb, rep)) = try_normalized(None, None)?
                {
                    normalized_indent_matches += 1;
                    resolved_spans.push((sb, eb, rep, idx));
                    continue;
                }
                all_matches
            }
        };

        if let Some(expected) = hunk.expected_occurrences {
            if selected.len() != expected {
                if selected.is_empty() {
                    let closest = find_closest_snippet(&lf_lines, &lf_old, hunk.start_line);
                    return Err(format!(
                        "hunk[{idx}]: 'old_str' not found in '{path}' (expected {expected} occurrence(s)).\n{}",
                        closest.format_hint()
                    ));
                }
                return Err(format!(
                    "hunk[{idx}]: expected {expected} occurrence(s) of 'old_str' in '{path}', found {}:\n{}",
                    selected.len(),
                    format_match_locations(&selected, &lf_lines)
                ));
            }
        } else if hunk.replace_all {
            if selected.is_empty() {
                let closest = find_closest_snippet(&lf_lines, &lf_old, hunk.start_line);
                return Err(format!(
                    "hunk[{idx}]: 'old_str' not found in '{path}'.\n{}",
                    closest.format_hint()
                ));
            }
        } else if selected.is_empty() {
            let closest = find_closest_snippet(&lf_lines, &lf_old, hunk.start_line);
            return Err(format!(
                "hunk[{idx}]: 'old_str' not found in '{path}'.\n{}",
                closest.format_hint()
            ));
        } else if selected.len() > 1 {
            return Err(format!(
                "hunk[{idx}]: 'old_str' matched {} times in '{path}'; provide more context, start_line/end_line, or expected_occurrences:\n{}",
                selected.len(),
                format_match_locations(&selected, &lf_lines)
            ));
        }

        for (start_byte, end_byte, _, _) in selected {
            resolved_spans.push((start_byte, end_byte, lf_new.clone(), idx));
        }
    }

    resolved_spans.sort_by_key(|(start, end, _, _)| (*start, *end));
    for pair in resolved_spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            let l0_start = byte_to_line_1(&line_starts, pair[0].0);
            let l0_end = byte_to_line_1(&line_starts, pair[0].1.saturating_sub(1).max(pair[0].0));
            let l1_start = byte_to_line_1(&line_starts, pair[1].0);
            let l1_end = byte_to_line_1(&line_starts, pair[1].1.saturating_sub(1).max(pair[1].0));
            return Err(format!(
                "overlapping edit ranges in '{path}': hunk[{}] (L{l0_start}..=L{l0_end}, bytes {}..{}) overlaps hunk[{}] (L{l1_start}..=L{l1_end}, bytes {}..{})",
                pair[0].3, pair[0].0, pair[0].1, pair[1].3, pair[1].0, pair[1].1
            ));
        }
    }

    let mut updated_lf = lf_text;
    let mut edited_ranges: Vec<(usize, usize)> = Vec::with_capacity(resolved_spans.len());
    let mut byte_delta: isize = 0;
    for (start, end, replacement, _) in &resolved_spans {
        let new_start = (*start as isize + byte_delta).max(0) as usize;
        let rep_len = replacement.len() as isize;
        let old_len = (*end - *start) as isize;
        let start_line_approx = byte_to_line_1(&line_starts, *start);
        // Compute exact line delta from prior replacements using current prefix before new_start.
        let _ = start_line_approx;
        byte_delta += rep_len - old_len;
        edited_ranges.push((new_start, new_start + replacement.len()));
    }
    for (start, end, replacement, _) in resolved_spans.iter().rev() {
        updated_lf.replace_range(*start..*end, replacement);
    }
    let updated_line_starts = compute_line_starts(&updated_lf);
    let edited_line_ranges: Vec<(usize, usize)> = edited_ranges
        .into_iter()
        .map(|(new_start, new_end)| {
            let s_line = byte_to_line_1(&updated_line_starts, new_start.min(updated_lf.len()));
            let end_probe = if new_end > new_start {
                new_end - 1
            } else {
                new_start
            }
            .min(updated_lf.len());
            let e_line = byte_to_line_1(&updated_line_starts, end_probe).max(s_line);
            (s_line, e_line)
        })
        .collect();

    let new_text = apply_line_ending(&updated_lf, line_ending);
    Ok(MultiReplaceResult {
        new_text,
        applied_replacements: resolved_spans.len(),
        line_ending,
        normalized_indent_matches,
        edited_ranges: edited_line_ranges,
    })
}

// ============================================================================
// 6. Lightweight Pure-Rust Symbol Extractor (`extract_symbols`)
// ============================================================================

/// Supported programming languages for lightweight symbol indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolLanguage {
    Rust,
    Python,
    TypeScript,
    JavaScript,
}

/// Kind of top-level or nested code symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Impl,
    Module,
    Class,
    Interface,
    TypeAlias,
    Export,
}

impl SymbolKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Module => "mod",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::TypeAlias => "type",
            Self::Export => "export",
        }
    }
}

/// Extracted code symbol with 1-based inclusive line span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeSymbol {
    pub name: String,
    pub kind: SymbolKind,
    pub language: SymbolLanguage,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub signature: String,
}

/// Infers a [`SymbolLanguage`] from a file path's extension.
#[must_use]
pub fn detect_symbol_language(path: &str) -> Option<SymbolLanguage> {
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some(SymbolLanguage::Rust),
        "py" | "pyi" => Some(SymbolLanguage::Python),
        "ts" | "tsx" | "mts" | "cts" => Some(SymbolLanguage::TypeScript),
        "js" | "jsx" | "mjs" | "cjs" => Some(SymbolLanguage::JavaScript),
        _ => None,
    }
}

/// Parses a user-supplied symbol kind label (including common aliases).
#[must_use]
pub fn parse_symbol_kind(raw: &str) -> Option<SymbolKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fn" | "function" => Some(SymbolKind::Function),
        "method" => Some(SymbolKind::Method),
        "struct" => Some(SymbolKind::Struct),
        "enum" => Some(SymbolKind::Enum),
        "trait" => Some(SymbolKind::Trait),
        "impl" => Some(SymbolKind::Impl),
        "mod" | "module" => Some(SymbolKind::Module),
        "class" => Some(SymbolKind::Class),
        "interface" => Some(SymbolKind::Interface),
        "type" | "type_alias" | "typealias" => Some(SymbolKind::TypeAlias),
        "export" => Some(SymbolKind::Export),
        _ => None,
    }
}

/// Extracts code symbols from `content` using the language inferred from `path`.
#[must_use]
pub fn extract_symbols(path: &str, content: &str) -> Vec<CodeSymbol> {
    let Some(lang) = detect_symbol_language(path) else {
        return Vec::new();
    };
    extract_symbols_for_language(lang, content)
}

/// Extracts code symbols from `content` for an explicit [`SymbolLanguage`].
#[must_use]
pub fn extract_symbols_for_language(language: SymbolLanguage, content: &str) -> Vec<CodeSymbol> {
    match language {
        SymbolLanguage::Rust => extract_rust_symbols(content),
        SymbolLanguage::Python => extract_python_symbols(content),
        SymbolLanguage::TypeScript | SymbolLanguage::JavaScript => {
            extract_ts_js_symbols(language, content)
        }
    }
}

/// Formats a compact LLM-friendly symbol outline for `path`.
#[must_use]
pub fn format_symbol_outline(path: &str, symbols: &[CodeSymbol]) -> String {
    if symbols.is_empty() {
        return format!("// {path} (no symbols found)");
    }
    let mut out = format!("// {path} ({} symbols)", symbols.len());
    for sym in symbols {
        let range = if sym.start_line == sym.end_line {
            format!("L{}", sym.start_line)
        } else {
            format!("L{}..L{}", sym.start_line, sym.end_line)
        };
        let kind = sym.kind.as_str();
        let owner = sym
            .container
            .as_deref()
            .map(|c| format!(" [{c}]"))
            .unwrap_or_default();
        let sig = compact_signature(&sym.signature);
        let _ = write!(out, "\n{range:<12} {kind:<9} {}{owner} — {sig}", sym.name);
    }
    out
}

fn compact_signature(sig: &str) -> String {
    let collapsed = sig.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_end_matches('{').trim();
    if trimmed.chars().count() > 100 {
        let cut: String = trimmed.chars().take(100).collect();
        format!("{cut}...")
    } else {
        trimmed.to_string()
    }
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

fn take_ident(s: &str) -> Option<(&str, &str)> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !is_ident_start(first) {
        return None;
    }
    let mut end = first.len_utf8();
    for (idx, ch) in chars {
        if is_ident_continue(ch) {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    Some((&s[..end], &s[end..]))
}

fn skip_balanced_group(s: &str, open: char, close: char) -> Option<&str> {
    if !s.starts_with(open) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(&s[idx + ch.len_utf8()..]);
            }
        }
    }
    None
}

fn count_braces(line: &str) -> (usize, usize) {
    let mut open = 0usize;
    let mut close = 0usize;
    for ch in line.chars() {
        if ch == '{' {
            open += 1;
        } else if ch == '}' {
            close += 1;
        }
    }
    (open, close)
}

#[derive(Debug, Clone)]
struct OpenBlock {
    symbol_idx: usize,
    name: String,
    kind: SymbolKind,
    open_depth: usize,
}

#[derive(Debug, Clone)]
struct PendingDecl {
    symbol_idx: usize,
    name: String,
    kind: SymbolKind,
    awaiting_body: bool,
}

// ---- Rust extractor ----

fn strip_rust_lines(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block_comment_depth = 0usize;
    let mut in_string = false;
    let mut raw_hashes: Option<usize> = None;

    for raw_line in content.lines() {
        let chars: Vec<char> = raw_line.chars().collect();
        let mut i = 0usize;
        let mut cleaned = String::with_capacity(raw_line.len());

        while i < chars.len() {
            if block_comment_depth > 0 {
                if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                    block_comment_depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            if let Some(hashes) = raw_hashes {
                if chars[i] == '"' {
                    let mut count = 0usize;
                    while count < hashes
                        && i + 1 + count < chars.len()
                        && chars[i + 1 + count] == '#'
                    {
                        count += 1;
                    }
                    if count == hashes {
                        raw_hashes = None;
                        i += 1 + hashes;
                        cleaned.push(' ');
                        continue;
                    }
                }
                i += 1;
                continue;
            }

            if in_string {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if chars[i] == '"' {
                    in_string = false;
                    cleaned.push(' ');
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            // Line comment.
            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                break;
            }
            // Block comment.
            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                block_comment_depth = 1;
                i += 2;
                continue;
            }
            // Raw string literal r"..." / r#"..."# / br#"..."#.
            if chars[i] == 'r'
                && (i == 0 || !is_ident_continue(chars[i - 1]) || chars[i - 1] == 'b')
            {
                let mut j = i + 1;
                while j < chars.len() && chars[j] == '#' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == '"' {
                    let prev_ok = i == 0
                        || !is_ident_continue(chars[i - 1])
                        || (chars[i - 1] == 'b' && (i < 2 || !is_ident_continue(chars[i - 2])));
                    if prev_ok {
                        raw_hashes = Some(j - i - 1);
                        i = j + 1;
                        cleaned.push(' ');
                        continue;
                    }
                }
            }
            // Normal string literal.
            if chars[i] == '"' {
                in_string = true;
                cleaned.push(' ');
                i += 1;
                continue;
            }
            // Char literal (avoid confusing Rust lifetimes like `'a` or `'static`).
            if chars[i] == '\'' {
                if i + 2 < chars.len() && chars[i + 1] == '\\' {
                    if i + 3 < chars.len() && chars[i + 3] == '\'' {
                        cleaned.push(' ');
                        i += 4;
                        continue;
                    }
                    // Handles escaped hex/unicode like '\x27' or '\u{27}' on same line.
                    let mut j = i + 2;
                    while j < chars.len() && j <= i + 10 && chars[j] != '\'' {
                        j += 1;
                    }
                    if j < chars.len() && chars[j] == '\'' {
                        cleaned.push(' ');
                        i = j + 1;
                        continue;
                    }
                } else if i + 2 < chars.len() && chars[i + 2] == '\'' {
                    cleaned.push(' ');
                    i += 3;
                    continue;
                }
            }

            cleaned.push(chars[i]);
            i += 1;
        }

        out.push(cleaned);
    }

    out
}

fn strip_rust_modifiers(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("pub") {
            let after_boundary = rest.chars().next();
            if after_boundary.is_none_or(|c| !is_ident_continue(c)) {
                let rest = rest.trim_start();
                if let Some(after_paren) = skip_balanced_group(rest, '(', ')') {
                    s = after_paren;
                    continue;
                }
                s = rest;
                continue;
            }
        }
        let mut matched = false;
        for kw in ["default", "async", "const", "unsafe"] {
            if let Some(rest) = s.strip_prefix(kw)
                && rest.chars().next().is_some_and(char::is_whitespace)
            {
                s = rest;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        if let Some(rest) = s.strip_prefix("extern")
            && rest.chars().next().is_some_and(char::is_whitespace)
        {
            let rest = rest.trim_start();
            // After stripping strings, ABI like `"C"` may already be whitespace-collapsed.
            if let Some(after_quote) = rest.strip_prefix('"')
                && let Some(end_q) = after_quote.find('"')
            {
                s = &after_quote[end_q + 1..];
                continue;
            }
            s = rest;
            continue;
        }
        break;
    }
    s.trim_start()
}

fn normalize_rust_impl_name(after_impl: &str) -> String {
    let mut s = after_impl.trim_start();
    if let Some(rest) = skip_balanced_group(s, '<', '>') {
        s = rest.trim_start();
    }
    let head = s
        .split('{')
        .next()
        .unwrap_or(s)
        .split(" where ")
        .next()
        .unwrap_or(s)
        .trim();
    // Strip trailing `where` token at line end.
    let head = head.strip_suffix("where").unwrap_or(head).trim();
    // Remove generic argument groups `<...>` while keeping `Trait for Type`.
    let mut out = String::with_capacity(head.len());
    let mut angle_depth = 0usize;
    for ch in head.chars() {
        match ch {
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            _ if angle_depth == 0 => out.push(ch),
            _ => {}
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let collapsed = collapsed.trim().to_string();
    if collapsed.is_empty() {
        "impl".to_string()
    } else {
        collapsed
    }
}

fn parse_rust_decl(cleaned_line: &str, in_impl_or_trait: bool) -> Option<(SymbolKind, String)> {
    let trimmed = cleaned_line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("use ") {
        return None;
    }
    let s = strip_rust_modifiers(trimmed);

    if let Some(rest) = s.strip_prefix("fn ") {
        let (name, _) = take_ident(rest.trim_start())?;
        let kind = if in_impl_or_trait {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        return Some((kind, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("struct ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Struct, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("enum ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Enum, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("trait ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Trait, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("mod ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Module, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("impl")
        && rest
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '<')
    {
        let name = normalize_rust_impl_name(rest);
        return Some((SymbolKind::Impl, name));
    }
    None
}

fn extract_rust_symbols(content: &str) -> Vec<CodeSymbol> {
    let raw_lines: Vec<&str> = content.lines().collect();
    let cleaned_lines = strip_rust_lines(content);
    let mut symbols: Vec<CodeSymbol> = Vec::new();
    let mut brace_depth = 0usize;
    let mut blocks: Vec<OpenBlock> = Vec::new();
    let mut pending: Option<PendingDecl> = None;

    for (idx, cleaned) in cleaned_lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw_trimmed = raw_lines.get(idx).copied().unwrap_or("").trim();
        let code_trimmed = cleaned.trim();

        let container_frame = blocks.last();
        let in_impl_or_trait =
            container_frame.is_some_and(|b| matches!(b.kind, SymbolKind::Impl | SymbolKind::Trait));
        let container_name = container_frame.map(|b| b.name.clone());

        let (opens, closes) = count_braces(cleaned);

        // Allow declarations only when not inside a function/method body.
        let in_fn_body = blocks
            .iter()
            .any(|b| matches!(b.kind, SymbolKind::Function | SymbolKind::Method));

        if pending.is_none()
            && !in_fn_body
            && let Some((kind, name)) = parse_rust_decl(cleaned, in_impl_or_trait)
        {
            let sym_idx = symbols.len();
            symbols.push(CodeSymbol {
                name: name.clone(),
                kind,
                language: SymbolLanguage::Rust,
                start_line: line_no,
                end_line: line_no,
                container: container_name,
                signature: raw_trimmed.to_string(),
            });
            pending = Some(PendingDecl {
                symbol_idx: sym_idx,
                name,
                kind,
                awaiting_body: true,
            });
        }

        if let Some(p) = pending.take()
            && p.awaiting_body
        {
            if opens > 0 {
                if opens > closes {
                    blocks.push(OpenBlock {
                        symbol_idx: p.symbol_idx,
                        name: p.name,
                        kind: p.kind,
                        open_depth: brace_depth + 1,
                    });
                } else {
                    symbols[p.symbol_idx].end_line = line_no;
                }
            } else if code_trimmed.ends_with(';') {
                symbols[p.symbol_idx].end_line = line_no;
            } else {
                pending = Some(p);
            }
        }

        // Update brace depth and close any finished blocks.
        let mut cur_depth = brace_depth;
        for ch in cleaned.chars() {
            if ch == '{' {
                cur_depth += 1;
            } else if ch == '}' {
                if let Some(finished) = blocks.pop_if(|top| cur_depth == top.open_depth) {
                    symbols[finished.symbol_idx].end_line = line_no;
                }
                cur_depth = cur_depth.saturating_sub(1);
            }
        }
        brace_depth = cur_depth;
    }

    let last_line = raw_lines.len().max(1);
    for open in blocks {
        symbols[open.symbol_idx].end_line = last_line;
    }
    if let Some(p) = pending {
        symbols[p.symbol_idx].end_line = symbols[p.symbol_idx].start_line;
    }

    symbols
}

// ---- Python extractor ----

fn python_indent_width(line: &str) -> usize {
    let mut width = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => width += 1,
            '\t' => width += 4,
            _ => break,
        }
    }
    width
}

fn parse_python_decl(trimmed: &str) -> Option<(SymbolKind, String)> {
    if let Some(rest) = trimmed.strip_prefix("async def ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Function, name.to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("def ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Function, name.to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("class ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Class, name.to_string()));
    }
    None
}

fn update_python_triple_quote(line: &str, state: &mut Option<&'static str>) -> bool {
    let starts_in_doc = state.is_some();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut single_quote: Option<u8> = None;

    while i < bytes.len() {
        if let Some(delim) = *state {
            let db = delim.as_bytes();
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i..].starts_with(db) {
                *state = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }

        if let Some(q) = single_quote {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                single_quote = None;
            }
            i += 1;
            continue;
        }

        if bytes[i] == b'#' {
            break;
        }
        if bytes[i..].starts_with(b"\"\"\"") {
            *state = Some("\"\"\"");
            i += 3;
            continue;
        }
        if bytes[i..].starts_with(b"'''") {
            *state = Some("'''");
            i += 3;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            single_quote = Some(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
    }

    starts_in_doc
}

fn extract_python_symbols(content: &str) -> Vec<CodeSymbol> {
    struct PyFrame {
        symbol_idx: usize,
        indent: usize,
        name: String,
        kind: SymbolKind,
        last_code_line: usize,
    }

    let mut symbols: Vec<CodeSymbol> = Vec::new();
    let mut stack: Vec<PyFrame> = Vec::new();
    let mut triple_quote: Option<&'static str> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let started_in_doc = update_python_triple_quote(raw_line, &mut triple_quote);
        let trimmed = raw_line.trim();
        let is_blank_or_comment = trimmed.is_empty() || trimmed.starts_with('#');

        if started_in_doc {
            for frame in &mut stack {
                frame.last_code_line = line_no;
            }
            continue;
        }

        if is_blank_or_comment {
            continue;
        }

        let indent = python_indent_width(raw_line);
        while let Some(top) = stack.last() {
            if indent <= top.indent {
                let finished = stack.pop().expect("checked non-empty");
                symbols[finished.symbol_idx].end_line = finished
                    .last_code_line
                    .max(symbols[finished.symbol_idx].start_line);
            } else {
                break;
            }
        }

        for frame in &mut stack {
            frame.last_code_line = line_no;
        }

        if let Some((raw_kind, name)) = parse_python_decl(trimmed) {
            let parent_class = stack
                .last()
                .filter(|f| f.kind == SymbolKind::Class)
                .map(|f| f.name.clone());
            let kind = if raw_kind == SymbolKind::Function && parent_class.is_some() {
                SymbolKind::Method
            } else {
                raw_kind
            };
            let sym_idx = symbols.len();
            symbols.push(CodeSymbol {
                name: name.clone(),
                kind,
                language: SymbolLanguage::Python,
                start_line: line_no,
                end_line: line_no,
                container: parent_class,
                signature: trimmed.to_string(),
            });
            stack.push(PyFrame {
                symbol_idx: sym_idx,
                indent,
                name,
                kind,
                last_code_line: line_no,
            });
        }
    }

    while let Some(finished) = stack.pop() {
        symbols[finished.symbol_idx].end_line = finished
            .last_code_line
            .max(symbols[finished.symbol_idx].start_line);
    }

    symbols
}

// ---- TypeScript / JavaScript extractor ----

fn strip_ts_js_lines(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block_comment = false;
    let mut quote: Option<char> = None;
    let mut in_template = false;
    let mut template_expr_depths: Vec<usize> = Vec::new();

    for raw_line in content.lines() {
        let chars: Vec<char> = raw_line.chars().collect();
        let mut i = 0usize;
        let mut cleaned = String::with_capacity(raw_line.len());

        while i < chars.len() {
            if in_block_comment {
                if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            if let Some(q) = quote {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if chars[i] == q {
                    quote = None;
                    cleaned.push(' ');
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            if in_template {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if chars[i] == '`' {
                    in_template = false;
                    cleaned.push(' ');
                    i += 1;
                } else if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    in_template = false;
                    template_expr_depths.push(1);
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            if !template_expr_depths.is_empty() {
                if chars[i] == '{' {
                    if let Some(d) = template_expr_depths.last_mut() {
                        *d += 1;
                    }
                } else if chars[i] == '}'
                    && let Some(d) = template_expr_depths.last_mut()
                {
                    *d -= 1;
                    if *d == 0 {
                        template_expr_depths.pop();
                        in_template = true;
                        i += 1;
                        continue;
                    }
                }
            }

            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                break;
            }
            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
            if chars[i] == '"' || chars[i] == '\'' {
                quote = Some(chars[i]);
                cleaned.push(' ');
                i += 1;
                continue;
            }
            if chars[i] == '`' {
                in_template = true;
                cleaned.push(' ');
                i += 1;
                continue;
            }

            cleaned.push(chars[i]);
            i += 1;
        }

        out.push(cleaned);
    }

    out
}

fn strip_ts_modifiers(mut s: &str, allow_class_member: bool) -> &str {
    let base_kws = [
        "export",
        "default",
        "declare",
        "abstract",
        "async",
        "public",
        "private",
        "protected",
        "readonly",
        "override",
        "static",
    ];
    loop {
        s = s.trim_start();
        let mut matched = false;
        for kw in base_kws {
            if !allow_class_member
                && matches!(
                    kw,
                    "public" | "private" | "protected" | "readonly" | "override" | "static"
                )
            {
                continue;
            }
            if let Some(rest) = s.strip_prefix(kw)
                && rest.chars().next().is_some_and(char::is_whitespace)
            {
                s = rest;
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }
    s.trim_start()
}

fn parse_ts_js_decl(
    cleaned_line: &str,
    class_container: Option<&str>,
) -> Option<(SymbolKind, String)> {
    let trimmed = cleaned_line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("import ") {
        return None;
    }

    if let Some(owner) = class_container {
        let mut s = strip_ts_modifiers(trimmed, true);
        if let Some(rest) = s.strip_prefix("get ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("set ") {
            s = rest.trim_start();
        }
        let s = s.strip_prefix('*').map_or(s, str::trim_start);
        if let Some((name, after_name)) = take_ident(s) {
            let blocked = [
                "if", "for", "while", "switch", "catch", "return", "new", "else", "do", "try",
                "super", "throw", "typeof", "await", "delete",
            ];
            let after_trim = after_name.trim_start();
            let after_generic =
                skip_balanced_group(after_trim, '<', '>').map_or(after_trim, str::trim_start);
            if !blocked.contains(&name) && after_generic.starts_with('(') {
                let _ = owner;
                return Some((SymbolKind::Method, name.to_string()));
            }
        }
        return None;
    }

    let is_exported = trimmed.starts_with("export ");
    let is_default_export = trimmed.starts_with("export default ");
    let s = strip_ts_modifiers(trimmed, false);

    if let Some(rest) = s.strip_prefix("function")
        && rest
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '*')
    {
        let rest = rest.trim_start();
        let rest = rest.strip_prefix('*').map_or(rest, str::trim_start);
        let name = take_ident(rest)
            .map(|(n, _)| n.to_string())
            .unwrap_or_else(|| "default".to_string());
        return Some((SymbolKind::Function, name));
    }

    if let Some(rest) = s.strip_prefix("class ") {
        let name = take_ident(rest.trim_start())
            .map(|(n, _)| n.to_string())
            .unwrap_or_else(|| "default".to_string());
        return Some((SymbolKind::Class, name));
    }

    if let Some(rest) = s.strip_prefix("interface ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Interface, name.to_string()));
    }

    if let Some(rest) = s.strip_prefix("type ") {
        let (name, after) = take_ident(rest.trim_start())?;
        let after_trim = after.trim_start();
        if after_trim.starts_with('=') || after_trim.starts_with('<') {
            return Some((SymbolKind::TypeAlias, name.to_string()));
        }
    }

    if is_exported {
        for kw in ["const ", "let ", "var "] {
            if let Some(rest) = s.strip_prefix(kw) {
                let (name, _) = take_ident(rest.trim_start())?;
                return Some((SymbolKind::Export, name.to_string()));
            }
        }
        if is_default_export {
            let expr = trimmed.trim_start_matches("export default ").trim();
            if !expr.is_empty() {
                let name = take_ident(expr)
                    .map(|(n, _)| n.to_string())
                    .unwrap_or_else(|| "default".to_string());
                return Some((SymbolKind::Export, name));
            }
        }
    }

    None
}

fn extract_ts_js_symbols(language: SymbolLanguage, content: &str) -> Vec<CodeSymbol> {
    let raw_lines: Vec<&str> = content.lines().collect();
    let cleaned_lines = strip_ts_js_lines(content);
    let mut symbols: Vec<CodeSymbol> = Vec::new();
    let mut brace_depth = 0usize;
    let mut blocks: Vec<OpenBlock> = Vec::new();
    let mut pending: Option<PendingDecl> = None;

    for (idx, cleaned) in cleaned_lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw_trimmed = raw_lines.get(idx).copied().unwrap_or("").trim();
        let code_trimmed = cleaned.trim();

        let top_block = blocks.last();
        let in_fn_or_method = blocks
            .iter()
            .any(|b| matches!(b.kind, SymbolKind::Function | SymbolKind::Method));
        let class_owner = top_block
            .filter(|b| b.kind == SymbolKind::Class && brace_depth == b.open_depth)
            .map(|b| b.name.clone());

        let (opens, closes) = count_braces(cleaned);

        if pending.is_none()
            && !in_fn_or_method
            && (brace_depth == 0 || class_owner.is_some())
            && let Some((kind, name)) = parse_ts_js_decl(cleaned, class_owner.as_deref())
        {
            let sym_idx = symbols.len();
            symbols.push(CodeSymbol {
                name: name.clone(),
                kind,
                language,
                start_line: line_no,
                end_line: line_no,
                container: if kind == SymbolKind::Method {
                    class_owner
                } else {
                    None
                },
                signature: raw_trimmed.to_string(),
            });
            pending = Some(PendingDecl {
                symbol_idx: sym_idx,
                name,
                kind,
                awaiting_body: true,
            });
        }

        if let Some(p) = pending.take()
            && p.awaiting_body
        {
            if opens > 0 {
                if opens > closes {
                    blocks.push(OpenBlock {
                        symbol_idx: p.symbol_idx,
                        name: p.name,
                        kind: p.kind,
                        open_depth: brace_depth + 1,
                    });
                } else {
                    symbols[p.symbol_idx].end_line = line_no;
                }
            } else if code_trimmed.ends_with(';')
                || (matches!(p.kind, SymbolKind::TypeAlias | SymbolKind::Export)
                    && !code_trimmed.ends_with('='))
            {
                symbols[p.symbol_idx].end_line = line_no;
            } else {
                pending = Some(p);
            }
        }

        let mut cur_depth = brace_depth;
        for ch in cleaned.chars() {
            if ch == '{' {
                cur_depth += 1;
            } else if ch == '}' {
                if let Some(finished) = blocks.pop_if(|top| cur_depth == top.open_depth) {
                    symbols[finished.symbol_idx].end_line = line_no;
                }
                cur_depth = cur_depth.saturating_sub(1);
            }
        }
        brace_depth = cur_depth;
    }

    let last_line = raw_lines.len().max(1);
    for open in blocks {
        symbols[open.symbol_idx].end_line = last_line;
    }
    if let Some(p) = pending {
        symbols[p.symbol_idx].end_line = symbols[p.symbol_idx].start_line;
    }

    symbols
}

// ============================================================================
// 7. Search Definition Weighting (`score_search_match`)
// ============================================================================

fn extract_line_def_name(rel_path: &str, line: &str) -> Option<String> {
    let trimmed = line.trim();
    match detect_symbol_language(rel_path) {
        Some(SymbolLanguage::Rust) => parse_rust_decl(trimmed, false)
            .map(|(_, name)| name)
            .or_else(|| {
                let s = strip_rust_modifiers(trimmed);
                for kw in ["type ", "const ", "static "] {
                    if let Some(rest) = s.strip_prefix(kw) {
                        return take_ident(rest.trim_start()).map(|(n, _)| n.to_string());
                    }
                }
                None
            }),
        Some(SymbolLanguage::Python) => parse_python_decl(trimmed).map(|(_, name)| name),
        Some(SymbolLanguage::TypeScript | SymbolLanguage::JavaScript) => {
            parse_ts_js_decl(trimmed, None)
                .or_else(|| parse_ts_js_decl(trimmed, Some("_")))
                .map(|(_, name)| name)
        }
        None => parse_rust_decl(trimmed, false)
            .or_else(|| parse_python_decl(trimmed))
            .or_else(|| parse_ts_js_decl(trimmed, None))
            .map(|(_, name)| name),
    }
}

fn is_comment_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("* ")
        || trimmed == "*"
        || trimmed.starts_with('#')
}

/// Scores a single matching line so definitions rank ahead of usages and comments.
///
/// - `3`: definition line whose declared symbol name matches `query` / `regex`
/// - `2`: definition line matched elsewhere on the line
/// - `1`: normal non-comment code or text match
/// - `0`: comment line match
#[must_use]
pub fn score_search_match(
    rel_path: &str,
    line: &str,
    query: &str,
    regex: Option<&SimpleRegex>,
) -> u8 {
    if is_comment_line(line) {
        return 0;
    }

    if let Some(def_name) = extract_line_def_name(rel_path, line) {
        let name_matches = if let Some(re) = regex {
            re.is_match(&def_name)
        } else {
            def_name
                .to_ascii_lowercase()
                .contains(&query.to_ascii_lowercase())
        };
        if name_matches {
            return 3;
        }
        return 2;
    }

    // Check heuristic definition keywords even for nested Rust/TS/JS lines.
    let trimmed = line.trim();
    if let Some((_, _)) = parse_rust_decl(trimmed, true) {
        return 2;
    }

    1
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "soma_text_match_{prefix}_{}_{}_{}",
                std::process::id(),
                nanos,
                seq
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    // ---- 1. SimpleRegex tests ----

    #[test]
    fn regex_literals_dots_and_quantifiers() {
        let re = SimpleRegex::compile("ab+c?d*", false).unwrap();
        assert_eq!(re.find("xxabbbddyy"), Some((2, 8)));
        assert_eq!(re.find("abc"), Some((0, 3)));
        assert!(!re.is_match("ac"));

        let dot = SimpleRegex::compile("a.b", false).unwrap();
        assert!(dot.is_match("axb"));
        assert!(dot.is_match("a中b"));
        assert!(!dot.is_match("a\nb"));
    }

    #[test]
    fn regex_anchors_and_multiline() {
        let re = SimpleRegex::compile("^bar$", false).unwrap();
        assert_eq!(re.find("foo\nbar\nbaz"), Some((4, 7)));
        assert!(!re.is_match("foobar"));
        assert!(!re.is_match("barbaz"));

        let empty_line = SimpleRegex::compile("^$", false).unwrap();
        assert_eq!(empty_line.find("a\n\nb"), Some((2, 2)));
        assert_eq!(empty_line.find(""), Some((0, 0)));
    }

    #[test]
    fn regex_classes_shorthands_and_escapes() {
        let re = SimpleRegex::compile(r"^\w+\s+=\s+\d+(\.\d+)?$", false).unwrap();
        assert!(re.is_match("count_1 = 42.5"));
        assert!(re.is_match("x = 0"));
        assert!(!re.is_match("x = abc"));

        let neg = SimpleRegex::compile(r"[^0-9a-f]+", false).unwrap();
        assert_eq!(neg.find("12abXYZ34"), Some((4, 7)));

        let inverted_shorthand = SimpleRegex::compile(r"\D+\W+\S+", false).unwrap();
        assert!(inverted_shorthand.is_match("abc!@#xyz"));

        let escaped = SimpleRegex::compile(r"\(a\+b\)\*\[\d\]", false).unwrap();
        assert!(escaped.is_match("(a+b)*[7]"));
    }

    #[test]
    fn regex_alternation_grouping_and_case_insensitive() {
        let re = SimpleRegex::compile("(cat|dog|鸟)+", true).unwrap();
        assert_eq!(re.find("my DOGCat鸟!"), Some((3, 12)));
        assert!(!re.is_match("fish"));

        let cls = SimpleRegex::compile("[a-f]+", true).unwrap();
        assert_eq!(cls.find("zzABcdEF99"), Some((2, 8)));

        let neg_cls = SimpleRegex::compile("[^a-c]+", true).unwrap();
        assert_eq!(neg_cls.find("aBcXYZabc"), Some((3, 6)));
    }

    #[test]
    fn regex_utf8_byte_ranges() {
        let re = SimpleRegex::compile("你好.+世界", false).unwrap();
        let text = "前缀：你好，Rust 世界！";
        let (start, end) = re.find(text).expect("should match utf8");
        assert_eq!(&text[start..end], "你好，Rust 世界");
    }

    #[test]
    fn regex_errors_on_invalid_syntax() {
        assert!(SimpleRegex::compile("(abc", false).is_err());
        assert!(SimpleRegex::compile("abc)", false).is_err());
        assert!(SimpleRegex::compile("[abc", false).is_err());
        assert!(SimpleRegex::compile("abc]", false).is_err());
        assert!(SimpleRegex::compile(r"abc\", false).is_err());
        assert!(SimpleRegex::compile(r"[a\", false).is_err());
        assert!(SimpleRegex::compile("[z-a]", false).is_err());
        assert!(SimpleRegex::compile("*abc", false).is_err());
    }

    #[test]
    fn regex_redos_linear_time_safety() {
        let re = SimpleRegex::compile("(a+)+b", false).unwrap();
        let evil = "a".repeat(200);
        let start = Instant::now();
        assert!(!re.is_match(&evil));
        assert!(
            start.elapsed().as_millis() < 200,
            "Thompson NFA must finish in linear time without backtracking"
        );

        let evil_alt = SimpleRegex::compile("(a|aa)*b", false).unwrap();
        assert!(!evil_alt.is_match(&"a".repeat(150)));
    }

    // ---- 2. glob_matches tests ----

    #[test]
    fn glob_basic_wildcards_and_basename_fallback() {
        assert!(glob_matches("*.rs", "src/main.rs"));
        assert!(glob_matches("*.rs", "main.rs"));
        assert!(!glob_matches("*.rs", "src/main.ts"));
        assert!(glob_matches("file_?.txt", "dir/file_1.txt"));
        assert!(!glob_matches("file_?.txt", "dir/file_12.txt"));
        assert!(glob_matches("src\\*\\*.rs", "src/sub/mod.rs"));
    }

    #[test]
    fn glob_double_star_and_brace_expansion() {
        assert!(glob_matches("**/*.rs", "main.rs"));
        assert!(glob_matches("**/*.rs", "a/b/c/main.rs"));
        assert!(glob_matches("src/**/mod.rs", "src/mod.rs"));
        assert!(glob_matches("src/**/mod.rs", "src/a/b/mod.rs"));
        assert!(!glob_matches("src/**/mod.rs", "tests/a/mod.rs"));

        assert!(glob_matches("*.{rs,toml,md}", "crates/soma/Cargo.toml"));
        assert!(glob_matches(
            "{src,tests}/**/*.{rs,txt}",
            "tests/unit/a.txt"
        ));
        assert!(!glob_matches("{src,tests}/**/*.{rs,txt}", "docs/a.txt"));
    }

    // ---- 3. GitIgnoreStack tests ----

    #[test]
    fn gitignore_always_ignores_git_and_handles_basic_rules() {
        let tmp = TempDirGuard::new("gitignore_basic");
        fs::write(
            tmp.path().join(".gitignore"),
            "# comment line\n\
             \\#literal_hash.txt\n\
             *.log\n\
             !important.log\n\
             build/\n\
             /root_only.txt\n\
             trailing_space   \n\
             escaped_space\\ \n",
        )
        .unwrap();

        let stack = GitIgnoreStack::load_for_root(tmp.path());

        // .git always ignored
        assert!(stack.is_ignored(".git", true));
        assert!(stack.is_ignored(".git/config", false));
        assert!(stack.is_ignored("sub/.git/HEAD", false));

        // Comments and escaped #
        assert!(!stack.is_ignored("# comment line", false));
        assert!(stack.is_ignored("#literal_hash.txt", false));

        // Negation
        assert!(stack.is_ignored("debug.log", false));
        assert!(stack.is_ignored("nested/debug.log", false));
        assert!(!stack.is_ignored("important.log", false));
        assert!(!stack.is_ignored("nested/important.log", false));

        // Directory-only rule
        assert!(stack.is_ignored("build", true));
        assert!(stack.is_ignored("build/output.o", false));
        assert!(!stack.is_ignored("build", false));

        // Root-anchored rule
        assert!(stack.is_ignored("root_only.txt", false));
        assert!(!stack.is_ignored("sub/root_only.txt", false));

        // Trailing whitespace vs escaped trailing space
        assert!(stack.is_ignored("trailing_space", false));
        assert!(!stack.is_ignored("trailing_space   ", false));
        assert!(stack.is_ignored("escaped_space ", false));
    }

    #[test]
    fn gitignore_nested_override_and_negation() {
        let tmp = TempDirGuard::new("gitignore_nested");
        let sub = tmp.path().join("packages").join("app");
        fs::create_dir_all(&sub).unwrap();

        fs::write(tmp.path().join(".gitignore"), "*.tmp\ndist/\n").unwrap();
        fs::write(sub.join(".gitignore"), "!keep.tmp\nsecret.json\n").unwrap();

        let mut stack = GitIgnoreStack::load_for_root(tmp.path());
        stack.push_dir(tmp.path(), &sub);

        assert!(stack.is_ignored("root.tmp", false));
        assert!(stack.is_ignored("packages/app/drop.tmp", false));
        assert!(!stack.is_ignored("packages/app/keep.tmp", false));
        assert!(stack.is_ignored("packages/app/secret.json", false));
        assert!(!stack.is_ignored("other/secret.json", false));
    }

    // ---- 4. build_multi_hunk_unified_diff tests ----

    #[test]
    fn unified_diff_identical_returns_empty() {
        assert_eq!(
            build_multi_hunk_unified_diff("a.rs", "line1\nline2\n", "line1\nline2\n", 3),
            ""
        );
    }

    #[test]
    fn unified_diff_multi_hunk_separated_and_merged() {
        let old_lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
        let mut new_lines = old_lines.clone();
        new_lines[1] = "line 2 modified".to_string();
        new_lines[18] = "line 19 modified".to_string();

        let old_text = old_lines.join("\n") + "\n";
        let new_text = new_lines.join("\n") + "\n";

        let diff = build_multi_hunk_unified_diff("src/demo.rs", &old_text, &new_text, 2);
        assert!(diff.starts_with("--- a/src/demo.rs\n+++ b/src/demo.rs\n"));
        assert_eq!(diff.matches("@@ ").count(), 2);
        assert!(diff.contains("@@ -1,4 +1,4 @@\n"));
        assert!(diff.contains("@@ -17,4 +17,4 @@\n"));
        assert!(diff.contains("-line 2\n+line 2 modified\n"));
        assert!(diff.contains("-line 19\n+line 19 modified\n"));

        // Overlapping context merges into a single hunk.
        let mut close_lines = old_lines;
        close_lines[1] = "line 2 modified".to_string();
        close_lines[4] = "line 5 modified".to_string();
        let close_text = close_lines.join("\n") + "\n";
        let merged = build_multi_hunk_unified_diff("src/demo.rs", &old_text, &close_text, 2);
        assert_eq!(merged.matches("@@ ").count(), 1);
    }

    #[test]
    fn unified_diff_utf8_and_large_fallback() {
        let old_utf8 = "第一行\n旧内容\n第三行\n";
        let new_utf8 = "第一行\n新内容\n第三行\n";
        let diff = build_multi_hunk_unified_diff("文档.md", old_utf8, new_utf8, 1);
        assert!(diff.contains("--- a/文档.md\n+++ b/文档.md\n"));
        assert!(diff.contains("-旧内容\n+新内容\n"));

        // Large file exceeding MAX_LCS_CELLS (700 * 700 = 490_000 > 400_000)
        let mut large_old = String::from("header\n");
        let mut large_new = String::from("header\n");
        for i in 0..700 {
            let _ = writeln!(large_old, "old_{i}");
            let _ = writeln!(large_new, "new_{i}");
        }
        large_old.push_str("footer\n");
        large_new.push_str("footer\n");

        let large_diff = build_multi_hunk_unified_diff("big.txt", &large_old, &large_new, 1);
        assert_eq!(large_diff.matches("@@ ").count(), 1);
        assert!(large_diff.contains(" header\n"));
        assert!(large_diff.contains("-old_0\n"));
        assert!(large_diff.contains("+new_699\n"));
        assert!(large_diff.contains(" footer\n"));
    }

    // ---- 5. apply_multi_replace tests ----

    #[test]
    fn multi_replace_preserves_crlf_and_handles_line_hints() {
        let orig = "alpha = 1\r\nvalue = 10\r\nmid = 0\r\nvalue = 10\r\nomega = 9\r\n";
        let hunks = vec![
            ReplaceHunk {
                old_str: "value = 10".to_string(),
                new_str: "value = 20".to_string(),
                start_line: Some(2),
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            },
            ReplaceHunk {
                old_str: "value = 10".to_string(),
                new_str: "value = 30".to_string(),
                start_line: Some(4),
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            },
        ];
        let res = apply_multi_replace("cfg.ini", orig, &hunks).unwrap();
        assert_eq!(res.line_ending, LineEnding::CrLf);
        assert_eq!(res.applied_replacements, 2);
        assert_eq!(
            res.new_text,
            "alpha = 1\r\nvalue = 20\r\nmid = 0\r\nvalue = 30\r\nomega = 9\r\n"
        );
    }

    #[test]
    fn multi_replace_reports_closest_snippet_on_miss() {
        let orig = "fn main() {\n    let count = 42;\n    println!(\"{count}\");\n}\n";
        let err = apply_multi_replace(
            "main.rs",
            orig,
            &[ReplaceHunk {
                old_str: "let count = 99;".to_string(),
                new_str: "let count = 100;".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            }],
        )
        .unwrap_err();
        assert!(err.contains("not found"));
        assert!(err.contains("L2:     let count = 42;"));
        assert!(err.contains("start_line=2, end_line=2"));
    }

    #[test]
    fn multi_replace_exact_match_reports_zero_normalized_matches() {
        let orig = "fn main() {\n    let x = 1;\n}\n";
        let res = apply_multi_replace(
            "main.rs",
            orig,
            &[ReplaceHunk {
                old_str: "    let x = 1;".to_string(),
                new_str: "    let x = 2;".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            }],
        )
        .unwrap();
        assert_eq!(res.normalized_indent_matches, 0);
        assert_eq!(res.new_text, "fn main() {\n    let x = 2;\n}\n");
    }

    #[test]
    fn multi_replace_heals_unique_indent_and_trailing_ws_and_reindents() {
        let orig = "fn run() {\n    if ready {   \n        step_a();\t\n    }\n}\n";
        let res = apply_multi_replace(
            "run.rs",
            orig,
            &[ReplaceHunk {
                old_str: "if ready {\n    step_a();\n}".to_string(),
                new_str: "if ready {\n    step_a();\n\n    step_b();\n}".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            }],
        )
        .unwrap();
        assert_eq!(res.normalized_indent_matches, 1);
        assert_eq!(
            res.new_text,
            "fn run() {\n    if ready {\n        step_a();\n\n        step_b();\n    }\n}\n"
        );
    }

    #[test]
    fn multi_replace_rejects_multiple_normalized_candidates_and_broken_relative_indent() {
        let dup = "fn a() {\n    let k = 1;\n}\nfn b() {\n        let k = 1;\n}\n";
        let err = apply_multi_replace(
            "dup.rs",
            dup,
            &[ReplaceHunk {
                old_str: "          let k = 1;".to_string(),
                new_str: "          let k = 2;".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            }],
        )
        .unwrap_err();
        assert!(err.contains("matched 2 times after whitespace/indent normalization"));
        assert!(err.contains("L2:") && err.contains("L5:"));

        let nested = "fn a() {\n    if x {\n        y();\n    }\n}\n";
        let err_rel = apply_multi_replace(
            "nested.rs",
            nested,
            &[ReplaceHunk {
                old_str: "if x {\ny();\n}".to_string(),
                new_str: "if x {\nz();\n}".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            }],
        )
        .unwrap_err();
        assert!(err_rel.contains("not found"));
    }

    #[test]
    fn multi_replace_miss_returns_plus_minus_five_line_window_and_hint() {
        let mut lines = Vec::new();
        for i in 1..=25 {
            if i == 12 {
                lines.push("    let special_timeout_ms = 4200;".to_string());
            } else {
                lines.push(format!("    let line_{i} = {i};"));
            }
        }
        let orig = format!("{}\n", lines.join("\n"));
        let err = apply_multi_replace(
            "cfg.rs",
            &orig,
            &[ReplaceHunk {
                old_str: "let special_timeout_ms = 9999;".to_string(),
                new_str: "let special_timeout_ms = 8000;".to_string(),
                start_line: None,
                end_line: None,
                expected_occurrences: None,
                replace_all: false,
            }],
        )
        .unwrap_err();
        assert!(err.contains("start_line=12, end_line=12"));
        assert!(err.contains("L7:") && err.contains("L12:") && err.contains("L17:"));
        assert!(!err.contains("L6:"));
        assert!(!err.contains("L18:"));
    }

    // ---- 6. extract_symbols tests ----

    #[test]
    fn symbol_extractor_handles_rust_python_and_ts() {
        let rs = r##"
// fn fake_comment() {}
pub struct Engine<'a> {
    name: &'a str,
}
impl<'a> Engine<'a> {
    pub unsafe async fn run(&self) -> usize {
        let s = r#"fn fake_raw() {}"#;
        let brace = '{';
        s.len() + usize::from(brace == '{')
    }
}
"##;
        let rs_syms = extract_symbols("engine.rs", rs);
        assert!(
            rs_syms
                .iter()
                .any(|s| s.name == "Engine" && s.kind == SymbolKind::Struct)
        );
        assert!(rs_syms.iter().any(|s| s.name == "run"
            && s.kind == SymbolKind::Method
            && s.container.as_deref() == Some("Engine")));
        assert!(!rs_syms.iter().any(|s| s.name.contains("fake_")));

        let py = "class Worker:\n    \"\"\"\n    def fake_doc():\n        pass\n    \"\"\"\n    async def start(self):\n        return 1\n\ndef helper():\n    return 2\n";
        let py_syms = extract_symbols("worker.py", py);
        assert!(py_syms.iter().any(|s| s.name == "Worker"
            && s.kind == SymbolKind::Class
            && s.start_line == 1
            && s.end_line == 7));
        assert!(py_syms.iter().any(|s| s.name == "start"
            && s.kind == SymbolKind::Method
            && s.container.as_deref() == Some("Worker")));
        assert!(py_syms.iter().any(|s| s.name == "helper"
            && s.kind == SymbolKind::Function
            && s.start_line == 9
            && s.end_line == 10));
        assert!(!py_syms.iter().any(|s| s.name == "fake_doc"));

        let ts = "export interface Config {\n  host: string;\n}\nexport type Id = string;\nexport class Client {\n  async fetch(url: string) {\n    const t = `hello {world}`;\n    return t;\n  }\n}\nexport const DEFAULT_PORT = 8080;\n";
        let ts_syms = extract_symbols("client.ts", ts);
        assert!(
            ts_syms
                .iter()
                .any(|s| s.name == "Config" && s.kind == SymbolKind::Interface)
        );
        assert!(
            ts_syms
                .iter()
                .any(|s| s.name == "Id" && s.kind == SymbolKind::TypeAlias)
        );
        assert!(ts_syms.iter().any(|s| s.name == "Client"
            && s.kind == SymbolKind::Class
            && s.start_line == 5
            && s.end_line == 10));
        assert!(ts_syms.iter().any(|s| s.name == "fetch"
            && s.kind == SymbolKind::Method
            && s.container.as_deref() == Some("Client")));
        assert!(
            ts_syms
                .iter()
                .any(|s| s.name == "DEFAULT_PORT" && s.kind == SymbolKind::Export)
        );
    }

    // ---- 7. score_search_match tests ----

    #[test]
    fn score_search_match_prioritizes_definitions() {
        assert_eq!(
            score_search_match("src/lib.rs", "// target_sym comment", "target_sym", None),
            0
        );
        assert_eq!(
            score_search_match("src/lib.rs", "let x = target_sym();", "target_sym", None),
            1
        );
        assert_eq!(
            score_search_match(
                "src/lib.rs",
                "pub fn other(x: target_sym) {",
                "target_sym",
                None
            ),
            2
        );
        assert_eq!(
            score_search_match("src/lib.rs", "pub fn target_sym() {", "target_sym", None),
            3
        );
    }
}
