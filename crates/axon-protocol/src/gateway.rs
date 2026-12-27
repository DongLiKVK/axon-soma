use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::capabilities::ProviderUsageReceipt;
use crate::tools::{PromptPlan, ToolCallRequest};
use crate::version::ProtocolVersion;

/// Versioned gateway completion request envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayRequest {
    pub protocol_version: ProtocolVersion,
    pub request_id: Uuid,
    pub model: String,
    pub plan: PromptPlan,
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
}

/// Versioned gateway completion response envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayResponse {
    pub protocol_version: ProtocolVersion,
    pub request_id: Uuid,
    pub model: String,
    pub output_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRequest>,
    pub usage: ProviderUsageReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

/// Payload variants for [`GatewayStreamEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GatewayStreamPayload {
    TextDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    ToolCallDelta {
        call_id: String,
        tool_name: String,
        arguments_delta: String,
    },
    ToolCallReady {
        request: ToolCallRequest,
    },
    Usage {
        receipt: ProviderUsageReceipt,
    },
    Completed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Versioned incremental gateway stream event envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayStreamEvent {
    pub protocol_version: ProtocolVersion,
    pub request_id: Uuid,
    pub sequence: u64,
    pub payload: GatewayStreamPayload,
}
