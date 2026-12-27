use axon_protocol::{ToolAccessMode, ToolSchema};
use serde_json::json;

pub(super) fn core_tool_specs() -> Vec<(ToolSchema, Vec<String>)> {
    vec![
        (
            ToolSchema {
                name: "list_files".to_string(),
                description: "List files.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_entries": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "read_file".to_string(),
                description: "Read file(s)/range/symbol.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "paths": { "type": "array", "items": { "type": "string" } },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" },
                        "symbol": { "type": "string" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "list_symbols".to_string(),
                description: "List symbols.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "query": { "type": "string" },
                        "kind": { "type": "string" },
                        "include_glob": { "type": "string" },
                        "max_symbols": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "read".to_string(), "symbols".to_string(), "index".to_string()],
        ),
        (
            ToolSchema {
                name: "search_text".to_string(),
                description: "Search text/regex.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string" },
                        "path": { "type": "string" },
                        "is_regex": { "type": "boolean" },
                        "case_sensitive": { "type": "boolean" },
                        "include_glob": { "type": "string" },
                        "exclude_glob": { "type": "string" },
                        "max_matches": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "search".to_string()],
        ),
        (
            ToolSchema {
                name: "edit_file".to_string(),
                description: "Edit file (single or edits[]).".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "old_str": { "type": "string" },
                        "new_str": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["old_str", "new_str"],
                                "properties": {
                                    "old_str": { "type": "string" },
                                    "new_str": { "type": "string" },
                                    "start_line": { "type": "integer" },
                                    "end_line": { "type": "integer" }
                                }
                            }
                        },
                        "replace_all": { "type": "boolean" },
                        "expected_occurrences": { "type": "integer" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string(), "edit".to_string()],
        ),
        (
            ToolSchema {
                name: "multi_replace".to_string(),
                description: "Multi-file atomic edit.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["old_str", "new_str"],
                                "properties": {
                                    "old_str": { "type": "string" },
                                    "new_str": { "type": "string" }
                                }
                            }
                        },
                        "files": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["path", "edits"],
                                "properties": {
                                    "path": { "type": "string" },
                                    "edits": {
                                        "type": "array",
                                        "items": {
                                            "type": "object",
                                            "required": ["old_str", "new_str"],
                                            "properties": {
                                                "old_str": { "type": "string" },
                                                "new_str": { "type": "string" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string(), "edit".to_string(), "batch".to_string()],
        ),
        (
            ToolSchema {
                name: "write_file".to_string(),
                description: "Write UTF-8 file.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string()],
        ),
        (
            ToolSchema {
                name: "remove_file".to_string(),
                description: "Remove a single regular file inside the workspace (refuses directories, symlinks, .git, and .soma).".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["fs".to_string(), "write".to_string(), "delete".to_string(), "remove".to_string()],
        ),
        (
            ToolSchema {
                name: "run_command".to_string(),
                description: "Run shell command.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string" },
                        "timeout_ms": { "type": "integer" }
                    }
                }),
                idempotent: false,
            },
            vec!["exec".to_string(), "shell".to_string()],
        ),
        (
            ToolSchema {
                name: "load_skill".to_string(),
                description: "Load the full body of a discovered SKILL.md skill by name.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string" },
                        "max_bytes": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["skills".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "web_fetch".to_string(),
                description: "Fetch a public HTTP/HTTPS URL as cleaned text with SSRF protection (blocks private/loopback/link-local addresses).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string" },
                        "max_bytes": { "type": "integer" },
                        "timeout_ms": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["web".to_string(), "read".to_string()],
        ),
    ]
}
