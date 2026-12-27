use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::segments::{CanonicalSegment, SessionMode};
use crate::version::ProtocolError;

/// Side-effect classification for a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccessMode {
    ReadOnly,
    Mutating,
}

/// Validates a tool or capability identifier against forbidden legacy names.
///
/// Rejects:
/// - `FastCtx` (case-insensitive, including `fastctx`, `fast_ctx`, `fast-ctx`)
/// - `background` (case-insensitive)
/// - `ops_job_*` (case-insensitive prefix)
pub fn validate_tool_identifier(name: &str) -> Result<(), ProtocolError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidIdentifier {
            identifier: name.to_string(),
            reason: "identifier must not be empty or whitespace".to_string(),
        });
    }

    let lower = trimmed.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-')
        .collect();

    if compact == "fastctx" || lower.contains("fastctx") || lower.contains("fast_ctx") {
        return Err(ProtocolError::ForbiddenLegacyIdentifier {
            identifier: name.to_string(),
            rule: "FastCtx (case-insensitive)".to_string(),
        });
    }

    if lower == "background" {
        return Err(ProtocolError::ForbiddenLegacyIdentifier {
            identifier: name.to_string(),
            rule: "background".to_string(),
        });
    }

    if lower.starts_with("ops_job_") {
        return Err(ProtocolError::ForbiddenLegacyIdentifier {
            identifier: name.to_string(),
            rule: "ops_job_*".to_string(),
        });
    }

    Ok(())
}

/// Structured tool declaration exposed to providers and `axon-ops-adapter`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub access_mode: ToolAccessMode,
    pub input_schema: serde_json::Value,
    #[serde(default)]
    pub idempotent: bool,
}

impl ToolSchema {
    /// Validates the schema's tool identifier against forbidden legacy names.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        validate_tool_identifier(&self.name)
    }
}

/// Typed tool invocation request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub access_mode: ToolAccessMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl ToolCallRequest {
    /// Validates the requested tool identifier against forbidden legacy names.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        validate_tool_identifier(&self.tool_name)
    }
}

/// Result returned by executing a [`ToolCallRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallResult {
    pub call_id: String,
    pub tool_name: String,
    pub ok: bool,
    pub output: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Execution policy verdict for a [`ToolCallRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ExecDecision {
    Allow { reason: String },
    PromptUser { reason: String, summary: String },
    Deny { reason: String },
}

/// Compiled prompt plan separating stable cacheable prefix from volatile suffix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptPlan {
    pub plan_id: Uuid,
    pub session_id: String,
    pub session_mode: SessionMode,
    pub model_id: String,
    pub provider_id: String,
    pub stable_prefix_segments: Vec<CanonicalSegment>,
    pub dynamic_suffix_segments: Vec<CanonicalSegment>,
    pub active_tools: Vec<ToolSchema>,
    pub prefix_bytes: u64,
    pub prefix_sha256: String,
    pub plan_fingerprint: String,
    pub compile_duration_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_from_plan_id: Option<Uuid>,
}

impl PromptPlan {
    /// Validates all active tool schemas against forbidden legacy identifiers.
    pub fn validate_tools(&self) -> Result<(), ProtocolError> {
        for tool in &self.active_tools {
            tool.validate()?;
        }
        Ok(())
    }
}
