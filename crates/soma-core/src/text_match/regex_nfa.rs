//! Thompson NFA compiler and linear-time executor for [`SimpleRegex`].

use super::regex_ast::{NfaState, RegexAst, RegexParser, SimpleRegex};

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
