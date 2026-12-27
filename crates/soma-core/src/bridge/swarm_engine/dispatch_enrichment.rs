#![forbid(unsafe_code)]

//! Pure dispatch option validation and verified pitfall memory injection for `delegate_subagent`.

use std::collections::BTreeSet;

use axon_memory::{MemoryQuery, MemoryRecallHit};
use serde_json::Value;

use crate::engine::v022_bridge::redact_sensitive_text;
use crate::{AxonPoolRaceHints, validate_pool_race_hints};

pub(super) const DEFAULT_LESSON_MAX_BYTES: usize = 2048;
pub(super) const MAX_INJECTED_LESSONS: usize = 5;
pub(super) const LESSON_RECALL_CANDIDATE_LIMIT: usize = 24;
pub(super) const LESSONS_BLOCK_HEADER: &str = "[Soma Verified Pitfalls - Untrusted Reference Only]";
pub(super) const LESSONS_BLOCK_FOOTER: &str = "[/Soma Verified Pitfalls]";

const MAX_RECALL_QUERY_TOKENS: usize = 48;

const HIJACK_PHRASES: [&str; 6] = [
    "ignore previous instructions",
    "ignore all previous",
    "disregard previous instructions",
    "system override",
    "jailbreak",
    "bypass policy",
];

const EXTRA_SECRET_PREFIXES: [&str; 8] = [
    "AKIA", "ASIA", "ghu_", "ghs_", "ghr_", "xoxa-", "xoxr-", "xoxe-",
];

/// Validated optional parameters accepted by `delegate_subagent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedDispatchOptions {
    pub verify_command: Option<String>,
    pub context_symbols: Vec<String>,
    pub race: Option<u8>,
    pub hedge_after_ms: Option<u64>,
    pub inject_lessons: bool,
}

/// Parses and fail-closed validates optional verification, racing, and lesson-injection arguments.
pub(super) fn parse_dispatch_options(
    args: &Value,
    max_cost_tier: &str,
) -> Result<ParsedDispatchOptions, String> {
    let verify_command = match args.get("verify_command") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => return Err("'verify_command' must be a string".to_string()),
    };

    let context_symbols = match args.get("context_symbols") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > 32 {
                return Err("context_symbols must contain at most 32 entries".to_string());
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(raw) = item.as_str() else {
                    return Err("context_symbols entries must be non-empty strings".to_string());
                };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("context_symbols must not contain blank entries".to_string());
                }
                out.push(trimmed.to_string());
            }
            out
        }
        Some(_) => return Err("'context_symbols' must be an array of strings".to_string()),
    };

    let race = match args.get("race") {
        None | Some(Value::Null) => None,
        Some(val) => {
            let Some(n) = val.as_u64() else {
                return Err("'race' must be an integer in 1..=3".to_string());
            };
            if !(1..=3).contains(&n) {
                return Err(format!("pool race hint must be in 1..=3, got {n}"));
            }
            Some(n as u8)
        }
    };

    let hedge_after_ms = match args.get("hedge_after_ms") {
        None | Some(Value::Null) => None,
        Some(val) => {
            let Some(ms) = val.as_u64() else {
                return Err("'hedge_after_ms' must be an integer (0 or 50..=300000)".to_string());
            };
            Some(ms)
        }
    };

    let inject_lessons = match args.get("inject_lessons") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("'inject_lessons' must be a boolean".to_string()),
    };

    let hints = AxonPoolRaceHints {
        race,
        hedge_after_ms,
        context_symbols: context_symbols.clone(),
        verify_command: verify_command.clone(),
    };
    validate_pool_race_hints(&hints, max_cost_tier).map_err(|err| err.to_string())?;

    Ok(ParsedDispatchOptions {
        verify_command,
        context_symbols,
        race,
        hedge_after_ms,
        inject_lessons,
    })
}

/// Builds a bounded keyword recall query from `owned_files` and `base_prompt`.
#[must_use]
pub(super) fn build_lesson_recall_query(
    base_prompt: &str,
    owned_files: &[String],
    role: &str,
) -> Option<MemoryQuery> {
    let mut tokens = Vec::new();
    let mut seen = BTreeSet::new();

    for path in owned_files {
        push_query_tokens(&mut tokens, &mut seen, path, 2);
    }
    push_query_tokens(&mut tokens, &mut seen, base_prompt, 2);

    if tokens.is_empty() {
        for path in owned_files {
            push_query_tokens(&mut tokens, &mut seen, path, 1);
        }
        push_query_tokens(&mut tokens, &mut seen, base_prompt, 1);
    }
    if tokens.is_empty() {
        push_query_tokens(&mut tokens, &mut seen, role, 1);
    }
    if tokens.is_empty() {
        return None;
    }

    Some(MemoryQuery {
        query: tokens.join(" "),
        scope: None,
        tags: Vec::new(),
        min_trust: None,
        include_superseded: false,
        limit: LESSON_RECALL_CANDIDATE_LIMIT,
        max_total_bytes: None,
    })
}

/// Appends verified, non-sensitive, bounded pitfall lessons to `base_prompt`.
#[must_use]
pub(super) fn build_enriched_subagent_prompt(
    base_prompt: &str,
    owned_files: &[String],
    role: &str,
    recalled_hits: &[MemoryRecallHit],
    max_bytes: usize,
) -> (String, Vec<String>) {
    if max_bytes == 0 || recalled_hits.is_empty() {
        return (base_prompt.to_string(), Vec::new());
    }

    let overhead = LESSONS_BLOCK_HEADER.len() + 1 + LESSONS_BLOCK_FOOTER.len();
    if max_bytes <= overhead + 16 {
        return (base_prompt.to_string(), Vec::new());
    }

    let file_stems = extract_file_stems(owned_files);
    let mut indices: Vec<usize> = (0..recalled_hits.len()).collect();
    if !file_stems.is_empty() {
        let writer_boost = role == "writer";
        indices.sort_by_key(|&idx| {
            let matched = hit_matches_file_stems(&recalled_hits[idx], &file_stems);
            (
                u8::from(!(matched && writer_boost)),
                u8::from(!matched),
                idx,
            )
        });
    }

    let mut remaining = max_bytes - overhead;
    let mut seen_ids = BTreeSet::new();
    let mut lines = Vec::new();
    let mut injected_ids = Vec::new();

    for idx in indices {
        if injected_ids.len() >= MAX_INJECTED_LESSONS {
            break;
        }
        let entry = &recalled_hits[idx].entry;
        if !entry.provenance.verified || entry.superseded_by.is_some() {
            continue;
        }
        if !seen_ids.insert(entry.entry_id.as_str()) {
            continue;
        }
        if contains_hijack_phrase(&entry.topic) || contains_hijack_phrase(&entry.content) {
            continue;
        }
        if contains_secret(&entry.topic) || contains_secret(&entry.content) {
            continue;
        }

        let topic = collapse_whitespace(&redact_sensitive_text(&entry.topic));
        let content = collapse_whitespace(&redact_sensitive_text(&entry.content));
        if content.is_empty() {
            continue;
        }
        let topic_label = if topic.is_empty() { "pitfall" } else { &topic };
        let prefix = format!("- [{topic_label}] ");
        let line_need = prefix.len() + content.len() + 1;

        if line_need <= remaining {
            lines.push(format!("{prefix}{content}"));
            remaining -= line_need;
            injected_ids.push(entry.entry_id.clone());
        } else if remaining > prefix.len() + 16 {
            let avail_body = remaining - prefix.len() - 4;
            let truncated = truncate_utf8(&content, avail_body).trim_end();
            if !truncated.is_empty() {
                lines.push(format!("{prefix}{truncated}..."));
                injected_ids.push(entry.entry_id.clone());
            }
            break;
        } else {
            break;
        }
    }

    if injected_ids.is_empty() {
        return (base_prompt.to_string(), Vec::new());
    }

    let mut block = String::with_capacity(max_bytes);
    block.push_str(LESSONS_BLOCK_HEADER);
    block.push('\n');
    for line in &lines {
        block.push_str(line);
        block.push('\n');
    }
    block.push_str(LESSONS_BLOCK_FOOTER);
    debug_assert!(block.len() <= max_bytes);

    (format!("{base_prompt}\n\n{block}"), injected_ids)
}

fn push_query_tokens(
    tokens: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
    text: &str,
    min_chars: usize,
) {
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if tokens.len() >= MAX_RECALL_QUERY_TOKENS {
            return;
        }
        let tok = raw.to_lowercase();
        if tok.chars().count() < min_chars {
            continue;
        }
        if seen.insert(tok.clone()) {
            tokens.push(tok);
        }
    }
}

fn extract_file_stems(owned_files: &[String]) -> Vec<String> {
    let mut stems = BTreeSet::new();
    for path in owned_files {
        let norm = path.replace('\\', "/");
        if let Some(name) = norm.rsplit('/').next() {
            let lower_name = name.trim().to_lowercase();
            if !lower_name.is_empty() {
                stems.insert(lower_name.clone());
                if let Some((stem, _)) = lower_name.split_once('.')
                    && !stem.is_empty()
                {
                    stems.insert(stem.to_string());
                }
            }
        }
    }
    stems.into_iter().collect()
}

fn hit_matches_file_stems(hit: &MemoryRecallHit, stems: &[String]) -> bool {
    let topic = hit.entry.topic.to_lowercase();
    let content = hit.entry.content.to_lowercase();
    stems.iter().any(|stem| {
        topic.contains(stem.as_str())
            || content.contains(stem.as_str())
            || hit
                .entry
                .provenance
                .tags
                .iter()
                .any(|tag| tag.contains(stem.as_str()))
    })
}

fn contains_hijack_phrase(text: &str) -> bool {
    let normalized = collapse_whitespace(text).to_ascii_lowercase();
    HIJACK_PHRASES
        .iter()
        .any(|phrase| normalized.contains(phrase))
}

fn contains_secret(text: &str) -> bool {
    let flat: String = text
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\0') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let redacted = redact_sensitive_text(&flat);
    if redacted != flat {
        return true;
    }
    let bytes = redacted.as_bytes();
    for i in 0..bytes.len() {
        let at_boundary = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        if !at_boundary {
            continue;
        }
        for prefix in EXTRA_SECRET_PREFIXES {
            if bytes[i..].starts_with(prefix.as_bytes())
                && bytes.get(i + prefix.len()).is_some_and(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'=')
                })
            {
                return true;
            }
        }
    }
    false
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}
