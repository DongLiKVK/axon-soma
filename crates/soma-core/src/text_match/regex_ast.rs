//! AST, character matchers, and recursive-descent parser for [`SimpleRegex`].

/// A linear-time regular expression engine backed by a Thompson NFA.
///
/// Guarantees $O(N \cdot |S|)$ matching time with zero catastrophic backtracking.
#[derive(Debug, Clone)]
pub struct SimpleRegex {
    pub(super) states: Vec<NfaState>,
    pub(super) start: usize,
    pub(super) case_insensitive: bool,
}

#[derive(Debug, Clone)]
pub(super) enum NfaState {
    Match,
    Split(usize, usize),
    Jump(usize),
    AnchorStart(usize),
    AnchorEnd(usize),
    Consume(CharMatcher, usize),
}

#[derive(Debug, Clone)]
pub(super) enum ClassItem {
    Char(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug, Clone)]
pub(super) enum CharMatcher {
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
    pub(super) fn matches(&self, ch: char, case_insensitive: bool) -> bool {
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
pub(super) enum RegexAst {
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

pub(super) struct RegexParser {
    chars: Vec<char>,
    pos: usize,
}

impl RegexParser {
    pub(super) fn new(pattern: &str) -> Self {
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

    pub(super) fn parse(mut self) -> Result<RegexAst, String> {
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
