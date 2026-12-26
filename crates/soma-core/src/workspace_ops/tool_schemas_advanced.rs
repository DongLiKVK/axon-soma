use axon_protocol::{ToolAccessMode, ToolSchema};
use serde_json::json;

pub(super) fn advanced_tool_specs() -> Vec<(ToolSchema, Vec<String>)> {
    vec![
        (
            ToolSchema {
                name: "lsp_definition".to_string(),
                description: "Jump to symbol definition via LSP (1-based line and character).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "line", "character"],
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "character": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["lsp".to_string(), "navigation".to_string()],
        ),
        (
            ToolSchema {
                name: "lsp_references".to_string(),
                description: "Find symbol references across the workspace via LSP (1-based line and character).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "line", "character"],
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "character": { "type": "integer" },
                        "include_declaration": { "type": "boolean" }
                    }
                }),
                idempotent: true,
            },
            vec!["lsp".to_string(), "navigation".to_string()],
        ),
        (
            ToolSchema {
                name: "enter_plan_mode".to_string(),
                description: "Switch session into read-only Plan mode to investigate and draft an implementation plan before editing.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "reason": { "type": "string" },
                        "target_permission_mode": { "type": "string", "enum": ["plan_only", "safe_auto", "auto_edit", "ask_all"] }
                    }
                }),
                idempotent: false,
            },
            vec!["plan".to_string(), "session".to_string()],
        ),
        (
            ToolSchema {
                name: "submit_plan".to_string(),
                description: "Persist the drafted plan to .soma/plans/<session>-<turn>.md and pause for user review/approval.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["summary", "markdown"],
                    "properties": {
                        "title": { "type": "string" },
                        "summary": { "type": "string" },
                        "markdown": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["plan".to_string(), "session".to_string()],
        ),
        (
            ToolSchema {
                name: "wait_subagent".to_string(),
                description: "Wait without busy-polling until any or all delegated subagent job_ids reach a terminal state (completed/failed) or timeout_ms elapses.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["job_ids"],
                    "additionalProperties": false,
                    "properties": {
                        "job_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "maxItems": 32,
                            "description": "One or more job IDs returned by delegate_subagent."
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["any", "all"],
                            "description": "Wait mode: 'any' returns when the first job finishes; 'all' waits for every job (default 'any')."
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 50,
                            "maximum": 300000,
                            "description": "Maximum wait duration in milliseconds (default 30000)."
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "subagent".to_string(),
                "wait".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "review_subagent_diff".to_string(),
                description: "Inspect git status, diff summary, unified diff, and owned_files boundary compliance of a completed writer subagent's isolated git worktree before deciding to apply or reject.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["job_id"],
                    "additionalProperties": false,
                    "properties": {
                        "job_id": {
                            "type": "string",
                            "description": "Job ID of a writer subagent whose worktree diff should be reviewed."
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "subagent".to_string(),
                "diff".to_string(),
                "review".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "plan_validate_dag".to_string(),
                description: "Validate a parallel plan execution DAG of slices (owned_files exclusivity, missing deps, cycles, traversal) and return deterministic parallel waves.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["slices"],
                    "additionalProperties": false,
                    "properties": {
                        "slices": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "required": ["slice_id", "title", "owned_files"],
                                "properties": {
                                    "slice_id": { "type": "string" },
                                    "title": { "type": "string" },
                                    "owned_files": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    },
                                    "depends_on": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    }
                                }
                            }
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "plan".to_string(),
                "dag".to_string(),
                "parallel".to_string(),
                "validate".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "race_worktree_candidates".to_string(),
                description: "Evaluate 2..=3 isolated git worktree candidates against owned_files boundaries and a sandboxed verify_command, returning a BestOfNSelectionReport (never auto-merges).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["candidates", "verify_command"],
                    "additionalProperties": false,
                    "properties": {
                        "candidates": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 3,
                            "items": {
                                "type": "object",
                                "required": ["candidate_id", "worktree_path"],
                                "properties": {
                                    "candidate_id": { "type": "string" },
                                    "worktree_path": { "type": "string" },
                                    "branch": { "type": "string" },
                                    "owned_files": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    },
                                    "generation_duration_ms": { "type": "integer" },
                                    "slot_id": { "type": "string" },
                                    "model_id": { "type": "string" }
                                }
                            }
                        },
                        "verify_command": { "type": "string" },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 600000
                        }
                    }
                }),
                idempotent: false,
            },
            vec![
                "race".to_string(),
                "worktree".to_string(),
                "best_of_n".to_string(),
                "subagent".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "invoke_tool".to_string(),
                description: "Call extended/MCP tool by name.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string" },
                        "arguments": { "type": "object" }
                    }
                }),
                idempotent: false,
            },
            vec![
                "tools".to_string(),
                "dispatch".to_string(),
                "invoke".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "load_tools".to_string(),
                description: "Discover extended/MCP tools (git, remove, LSP).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "names": { "type": "array", "items": { "type": "string" } },
                        "query": { "type": "string" },
                        "list_all": { "type": "boolean" }
                    }
                }),
                idempotent: true,
            },
            vec![
                "tools".to_string(),
                "schema".to_string(),
                "discovery".to_string(),
            ],
        ),
    ]
}
