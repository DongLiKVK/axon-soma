use std::fmt;

use serde::{Deserialize, Serialize};

use crate::encoding::{base64_decode, sha256_hex};
use crate::tools::ToolCallRequest;

/// Session lifecycle mode for prompt planning and replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    ColdStart,
    WarmSession,
    ResumedSession,
}

/// Provider-acknowledged state boundary for live compaction and cache continuity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConfirmedWatermark {
    pub turn_index: u64,
    pub prefix_sha256: String,
    pub confirmed_segment_count: usize,
}

/// Explicit trust tier with strict total order `Agent < Tool < User` (`User > Tool > Agent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    Agent,
    Tool,
    User,
}

/// Classification of a context fragment or canonical segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentKind {
    System,
    Developer,
    UserMessage,
    AssistantMessage,
    ToolOutput,
    MemoryRecall,
    CompactedSummary,
    AttachmentContext,
}

/// Structured tool call metadata attached to assistant fragments and canonical segments.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolCallMeta {
    pub call_id: String,
    pub tool_name: String,
    pub arguments_json: String,
}

impl ToolCallMeta {
    /// Constructs a [`ToolCallMeta`] from a [`ToolCallRequest`].
    #[must_use]
    pub fn from_request(req: &ToolCallRequest) -> Self {
        Self {
            call_id: req.call_id.clone(),
            tool_name: req.tool_name.clone(),
            arguments_json: req.arguments.to_string(),
        }
    }
}

/// Raw attributed context unit prior to canonicalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributedFragment {
    pub id: String,
    pub kind: SegmentKind,
    pub trust_tier: TrustTier,
    pub source: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_estimate: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// Maximum allowed decoded size for an inline base64 image attachment (8 MiB).
pub const MAX_INLINE_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Content-addressed out-of-band attachment reference.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub id: String,
    pub media_type: String,
    pub sha256: String,
    pub byte_len: u64,
    pub uri: String,
    pub trust_tier: TrustTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl fmt::Debug for AttachmentRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let uri_display = redact_data_uri(&self.uri);
        f.debug_struct("AttachmentRef")
            .field("id", &self.id)
            .field("media_type", &self.media_type)
            .field("sha256", &self.sha256)
            .field("byte_len", &self.byte_len)
            .field("uri", &uri_display)
            .field("trust_tier", &self.trust_tier)
            .field("label", &self.label)
            .finish()
    }
}

fn redact_data_uri(uri: &str) -> std::borrow::Cow<'_, str> {
    if uri
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
    {
        if let Some(comma_idx) = uri.find(',') {
            std::borrow::Cow::Owned(format!("{},[REDACTED]", &uri[..comma_idx]))
        } else {
            std::borrow::Cow::Borrowed("data:[REDACTED]")
        }
    } else {
        std::borrow::Cow::Borrowed(uri)
    }
}

impl AttachmentRef {
    /// Returns `true` when this attachment carries an `image/*` media type.
    #[must_use]
    pub fn is_image(&self) -> bool {
        self.media_type
            .trim()
            .to_ascii_lowercase()
            .starts_with("image/")
    }

    /// Parses an inline `data:<mime>;base64,<b64>` image URI for supported image MIME types
    /// (`image/png`, `image/jpeg`, `image/webp`), verifying valid base64 and that the decoded
    /// payload length is at most [`MAX_INLINE_IMAGE_BYTES`].
    #[must_use]
    pub fn parse_inline_image_base64(&self) -> Option<(&str, &str)> {
        let rest = self.uri.strip_prefix("data:")?;
        let (meta, b64) = rest.split_once(',')?;
        let mime = meta.strip_suffix(";base64")?;
        if !matches!(mime, "image/png" | "image/jpeg" | "image/webp") {
            return None;
        }
        if b64.is_empty() || b64.len() % 4 != 0 {
            return None;
        }
        if (b64.len() / 4).saturating_mul(3) > MAX_INLINE_IMAGE_BYTES + 2 {
            return None;
        }
        let decoded = base64_decode(b64).ok()?;
        if decoded.len() > MAX_INLINE_IMAGE_BYTES {
            return None;
        }
        Some((mime, b64))
    }
}

/// Receipt recorded when an inline image attachment is dehydrated into a compact reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DehydratedImageReceipt {
    pub segment_id: String,
    pub attachment_id: String,
    pub media_type: String,
    pub byte_len: u64,
    pub blob_sha256: String,
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub estimated_tokens_saved: u64,
}

/// Normalized, cache-addressable prompt segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalSegment {
    pub segment_id: String,
    pub kind: SegmentKind,
    pub trust_tier: TrustTier,
    pub cacheable: bool,
    pub content: String,
    pub content_sha256: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl CanonicalSegment {
    /// Constructs a [`CanonicalSegment`] and computes its lowercase hex SHA-256 content digest.
    #[must_use]
    pub fn new(
        segment_id: impl Into<String>,
        kind: SegmentKind,
        trust_tier: TrustTier,
        cacheable: bool,
        content: impl Into<String>,
        attachments: Vec<AttachmentRef>,
    ) -> Self {
        let content = content.into();
        let content_sha256 = sha256_hex(content.as_bytes());
        Self {
            segment_id: segment_id.into(),
            kind,
            trust_tier,
            cacheable,
            content,
            content_sha256,
            attachments,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Attaches structured tool call metadata to this segment.
    #[must_use]
    pub fn with_tool_calls(mut self, tool_calls: Vec<ToolCallMeta>) -> Self {
        self.tool_calls = tool_calls;
        self
    }

    /// Attaches tool output correlation metadata (`tool_call_id` and `tool_name`) to this segment.
    #[must_use]
    pub fn with_tool_output_meta(
        mut self,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
    ) -> Self {
        self.tool_call_id = Some(call_id.into());
        self.tool_name = Some(tool_name.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{AttachmentRef, TrustTier, redact_data_uri};

    #[test]
    fn redact_data_uri_handles_multibyte_utf8_without_panic() {
        for (uri, expected) in [
            ("abc\u{4E2D}", "abc\u{4E2D}"),
            ("ab\u{4E2D}c", "ab\u{4E2D}c"),
            ("data:abc\u{4E2D}", "data:[REDACTED]"),
            ("data:abcd\u{4E2D}", "data:[REDACTED]"),
            ("DATA:abcd\u{4E2D}", "data:[REDACTED]"),
            ("data:abc\u{4E2D},secret", "data:abc\u{4E2D},[REDACTED]"),
            (
                "\u{4E2D}\u{4E2D}\u{4E2D}\u{4E2D}",
                "\u{4E2D}\u{4E2D}\u{4E2D}\u{4E2D}",
            ),
        ] {
            assert_eq!(redact_data_uri(uri).as_ref(), expected, "uri={uri:?}");
            let att = AttachmentRef {
                id: "att-utf8".to_string(),
                media_type: "text/plain".to_string(),
                sha256: "0".repeat(64),
                byte_len: 1,
                uri: uri.to_string(),
                trust_tier: TrustTier::User,
                label: None,
            };
            let dbg = format!("{att:?}");
            assert!(dbg.contains(expected), "dbg={dbg}");
        }
    }
}
