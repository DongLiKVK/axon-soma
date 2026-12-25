//! Standalone pure-Rust text matching, globbing, `.gitignore` filtering, and
//! multi-hunk unified diff utilities.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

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
}
