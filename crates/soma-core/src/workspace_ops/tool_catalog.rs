use std::collections::{BTreeMap, HashSet};

use axon_ops_adapter::{LoadedToolSchema, ToolDirectoryEntry};

/// Splits a tool discovery query into deduplicated lowercase alphanumeric tokens.
#[must_use]
pub(crate) fn tokenize_tool_query(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| !c.is_ascii_alphanumeric()) {
        let tok = raw.to_ascii_lowercase();
        if !tok.is_empty() && seen.insert(tok.clone()) {
            tokens.push(tok);
        }
    }
    tokens
}

/// Computes a multi-token relevance score for a tool directory entry.
#[must_use]
pub(crate) fn score_tool_directory_entry(entry: &ToolDirectoryEntry, tokens: &[String]) -> u32 {
    if tokens.is_empty() {
        return 1;
    }
    let name_lower = entry.name.to_ascii_lowercase();
    let name_segs: Vec<&str> = name_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let summary_lower = entry.summary.to_ascii_lowercase();
    let tags_lower: Vec<String> = entry.tags.iter().map(|t| t.to_ascii_lowercase()).collect();

    let mut total_score = 0u32;
    let mut matched_tokens = 0u32;
    for tok in tokens {
        let mut tok_score = 0u32;
        if name_lower == *tok {
            tok_score += 100;
        }
        if name_segs.contains(&tok.as_str()) {
            tok_score += 15;
        } else if name_lower.contains(tok.as_str()) {
            tok_score += 10;
        }
        if tags_lower.iter().any(|tag| tag == tok) {
            tok_score += 8;
        } else if tags_lower.iter().any(|tag| tag.contains(tok.as_str())) {
            tok_score += 5;
        }
        if summary_lower.contains(tok.as_str()) {
            tok_score += 3;
        }
        if tok_score > 0 {
            matched_tokens += 1;
            total_score += tok_score;
        }
    }
    if matched_tokens == 0 {
        0
    } else {
        total_score + matched_tokens * 20
    }
}

/// Minimal 4-tool surface (`read_file`, `edit_file`, `write_file`, `run_command`) for
/// ultra-low-overhead coding loops and A/B benchmarking against minimal harnesses.
pub const MINIMAL_CORE_TOOLS: &[&str] = &["read_file", "edit_file", "write_file", "run_command"];

/// Slim 4+2 progressive tool surface: the 4 minimal editing/shell tools plus `invoke_tool`
/// and `load_tools` so extended/MCP tools remain dynamically discoverable with minimal Round 1 cost.
pub const SLIM_PROGRESSIVE_CORE_TOOLS: &[&str] = &[
    "read_file",
    "edit_file",
    "write_file",
    "run_command",
    "invoke_tool",
    "load_tools",
];

/// Core built-in tools plus `invoke_tool` and `load_tools` kept immutable on Round 1 under
/// progressive tool loading to preserve provider KV cache prefix bytes.
pub const PROGRESSIVE_CORE_TOOLS: &[&str] = &[
    "list_files",
    "read_file",
    "list_symbols",
    "glob_files",
    "search_text",
    "edit_file",
    "write_file",
    "multi_replace",
    "run_command",
    "invoke_tool",
    "load_tools",
];

pub(super) fn build_builtin_tools() -> (BTreeMap<String, LoadedToolSchema>, Vec<ToolDirectoryEntry>)
{
    let mut specs = Vec::new();
    specs.extend(super::tool_schemas_core::core_tool_specs());
    specs.extend(super::tool_schemas_workflow::workflow_tool_specs());
    specs.extend(super::tool_schemas_advanced::advanced_tool_specs());

    let mut tools = BTreeMap::new();
    let mut directory = Vec::new();
    for (schema, tags) in specs {
        let entry = ToolDirectoryEntry {
            name: schema.name.clone(),
            summary: schema.description.clone(),
            access_mode: schema.access_mode,
            tags,
        };
        let loaded = LoadedToolSchema::from_schema(schema).expect("valid builtin schema");
        tools.insert(entry.name.clone(), loaded);
        directory.push(entry);
    }
    (tools, directory)
}
