use axon_protocol::{ToolAccessMode, ToolSchema};
use serde_json::json;

pub(super) fn workflow_tool_specs() -> Vec<(ToolSchema, Vec<String>)> {
    vec![
        (
            ToolSchema {
                name: "start_background_command".to_string(),
                description: "Start a persistent/long-running command in the workspace under the configured sandbox profile (requires approval).".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["exec".to_string(), "process".to_string()],
        ),
        (
            ToolSchema {
                name: "background_command_status".to_string(),
                description: "Poll status and bounded log tail for a running or finished background command.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["proc_id"],
                    "properties": {
                        "proc_id": { "type": "string" },
                        "tail_lines": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["exec".to_string(), "process".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "stop_background_command".to_string(),
                description: "Terminate a background command and its process tree.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "required": ["proc_id"],
                    "properties": {
                        "proc_id": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["exec".to_string(), "process".to_string()],
        ),
        (
            ToolSchema {
                name: "context_recall".to_string(),
                description: "Recall offloaded or folded content from this session's Shadow archive (single-session only; supports fold:index, fold:<id>:catalog, ingress:<call_id>, cut:<id>, fold:<id>#L1-L50; no file paths or cross-session reads).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["find", "read"] },
                        "query": { "type": "string" },
                        "case_sensitive": { "type": "boolean" },
                        "max_hits": { "type": "integer" },
                        "target": { "type": "string" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" },
                        "max_bytes": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["context".to_string(), "shadow".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "compact_context".to_string(),
                description: "Fold older conversation/tool context into a concise summary after archiving the full original segments into this session's Shadow Vault (Fail-Closed).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["fold"] },
                        "title": { "type": "string" },
                        "summary": { "type": "string" }
                    }
                }),
                idempotent: false,
            },
            vec!["context".to_string(), "compact".to_string()],
        ),
        (
            ToolSchema {
                name: "delegate_subagent".to_string(),
                description: "Delegate an isolated subagent task to the local axon-rs compute pool (127.0.0.1:4771). Defaults to max_cost_tier='free_pool'. Writer tasks require 1..=32 non-empty owned_files and automatically run inside an isolated git worktree.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["prompt"],
                    "additionalProperties": false,
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "Self-contained task assignment for the subagent."
                        },
                        "role": {
                            "type": "string",
                            "enum": ["readonly", "writer"],
                            "description": "Subagent role (defaults to 'readonly')."
                        },
                        "owned_files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Exclusive repo-relative file paths for role='writer' (1..=32 entries required)."
                        },
                        "max_cost_tier": {
                            "type": "string",
                            "description": "Maximum allowed cost tier (defaults to 'free_pool'; paid tiers are blocked unless explicitly enabled)."
                        },
                        "workspace_key": {
                            "type": "string",
                            "description": "Optional repository root path (defaults to active workspace root)."
                        },
                        "async_mode": {
                            "type": "boolean",
                            "description": "Dispatch asynchronously and return job_id immediately (defaults to true)."
                        },
                        "verify_command": { "type": "string", "description": "Optional verification command forwarded to Axon (recommended for writer)." },
                        "context_symbols": { "type": "array", "items": { "type": "string" }, "maxItems": 32, "description": "Optional context symbol hints (max 32 non-empty strings)." },
                        "race": { "type": "integer", "minimum": 1, "maximum": 3, "description": "Optional free_pool race fan-out (1..=3)." },
                        "hedge_after_ms": { "type": "integer", "minimum": 0, "maximum": 300000, "description": "Optional hedge delay in ms (0 or 50..=300000)." },
                        "inject_lessons": { "type": "boolean", "description": "Recall and inject verified pitfalls from memory (defaults to true)." }
                    }
                }),
                idempotent: false,
            },
            vec![
                "subagent".to_string(),
                "delegate".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "subagent_status".to_string(),
                description: "Query the current status, output summary, and worktree metadata of a delegated axon-rs or local subagent job by job_id.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["job_id"],
                    "additionalProperties": false,
                    "properties": {
                        "job_id": {
                            "type": "string",
                            "description": "Job ID returned by delegate_subagent."
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "subagent".to_string(),
                "status".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "axon_mission".to_string(),
                description: "Orchestrate a multi-step mission on the local Axon compute pool (:4771) with automatic DAG decomposition and dynamic model selection. Supports run, steer, pause, resume, rework, undo, and cancel. Restricted to free_pool by default; never falls back to local in-process subagents.".to_string(),
                access_mode: ToolAccessMode::Mutating,
                input_schema: json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["run", "steer", "pause", "resume", "rework", "undo", "cancel"],
                            "description": "Mission lifecycle action (defaults to 'run')."
                        },
                        "prompt": {
                            "type": "string",
                            "description": "Goal or steering instruction (required for 'run' and 'steer')."
                        },
                        "mission_id": {
                            "type": "string",
                            "description": "Target mission ID (required for all actions except 'run')."
                        },
                        "focus_files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "maxItems": 32,
                            "description": "Optional repo-relative focus file hints (max 32)."
                        },
                        "verify_command": {
                            "type": "string",
                            "description": "Optional verification command for the mission."
                        },
                        "clarification_reply": {
                            "type": "string",
                            "description": "User reply when resuming a mission waiting for clarification."
                        },
                        "approval": {
                            "type": "string",
                            "enum": ["once", "today", "deny"],
                            "description": "Approval decision when responding to needs_action."
                        },
                        "steer_mode": {
                            "type": "string",
                            "enum": ["amend", "restart"],
                            "description": "Steering mode for action='steer' (default 'amend')."
                        },
                        "max_cost_tier": {
                            "type": "string",
                            "description": "Maximum allowed cost tier (defaults to 'free_pool'; paid tiers are blocked)."
                        },
                        "workspace_key": {
                            "type": "string",
                            "description": "Optional absolute repository root path (defaults to active workspace)."
                        }
                    }
                }),
                idempotent: false,
            },
            vec![
                "mission".to_string(),
                "orchestrate".to_string(),
                "subagent".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "axon_mission_watch".to_string(),
                description: "Wait via Condvar wakeup on Axon (:4771) until a mission reaches needs_action, a terminal state (completed/failed/cancelled), or timeout_ms elapses.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["mission_id"],
                    "additionalProperties": false,
                    "properties": {
                        "mission_id": {
                            "type": "string",
                            "description": "Mission ID returned by axon_mission."
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 120000,
                            "description": "Maximum wait duration in milliseconds (default 30000, max 120000)."
                        }
                    }
                }),
                idempotent: true,
            },
            vec![
                "mission".to_string(),
                "watch".to_string(),
                "wait".to_string(),
                "axon".to_string(),
            ],
        ),
        (
            ToolSchema {
                name: "glob_files".to_string(),
                description: "Find by glob.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["pattern"],
                    "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string" },
                        "sort_by": { "type": "string", "enum": ["path", "mtime"] },
                        "max_results": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["fs".to_string(), "search".to_string(), "glob".to_string()],
        ),
        (
            ToolSchema {
                name: "git_status".to_string(),
                description: "Show workspace git branch, HEAD SHA, and changed files (read-only, no shell approval).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({ "type": "object", "properties": {} }),
                idempotent: true,
            },
            vec!["git".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "git_diff".to_string(),
                description: "Show workspace git diff (read-only, optional path and staged flag, no shell approval).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "staged": { "type": "boolean" },
                        "max_bytes": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["git".to_string(), "read".to_string()],
        ),
        (
            ToolSchema {
                name: "todo_write".to_string(),
                description: "Replace the session structured task checklist (statuses: pending, in_progress, completed).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["todos"],
                    "properties": {
                        "todos": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id", "content", "status"],
                                "properties": {
                                    "id": { "type": "string" },
                                    "content": { "type": "string" },
                                    "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                                }
                            }
                        }
                    }
                }),
                idempotent: false,
            },
            vec!["session".to_string(), "todo".to_string()],
        ),
        (
            ToolSchema {
                name: "ask_user".to_string(),
                description: "Ask the user a structured clarifying question and pause until answered.".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["question"],
                    "properties": {
                        "question": { "type": "string" },
                        "options": { "type": "array", "items": { "type": "string" } },
                        "context": { "type": "string" },
                        "allow_freeform": { "type": "boolean" }
                    }
                }),
                idempotent: false,
            },
            vec!["session".to_string(), "clarify".to_string()],
        ),
        (
            ToolSchema {
                name: "lsp_diagnostics".to_string(),
                description: "Get real-time LSP compiler/type diagnostics for a file or the workspace (gracefully degrades if server absent).".to_string(),
                access_mode: ToolAccessMode::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_items": { "type": "integer" }
                    }
                }),
                idempotent: true,
            },
            vec!["lsp".to_string(), "diagnostics".to_string()],
        ),
    ]
}
