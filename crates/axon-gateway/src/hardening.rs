use axon_protocol::{
    MAX_INLINE_IMAGE_BYTES, PromptPlan, ProviderUsageReceipt, ToolSchema, UsageProvenance,
    base64_decode,
};
use serde_json::{Map, Value, json};

use crate::GatewayError;

pub(crate) const MAX_TOOL_CALL_INDEX: usize = 1024;
pub(crate) const MAX_TOOL_CALLS_PER_RESPONSE: usize = 256;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;

const REASONING_TOKENS_TAG: &str = ";reasoning_tokens=";

/// Validates inline `data:` image attachments pre-I/O so oversized or malformed
/// image payloads fail loudly without leaking base64 content in error messages.
///
/// Non-`data:` URIs (such as `cas://`, `file://`, or dehydrated references) are ignored.
pub(crate) fn validate_inline_image_attachments(plan: &PromptPlan) -> Result<(), GatewayError> {
    for seg in plan
        .stable_prefix_segments
        .iter()
        .chain(plan.dynamic_suffix_segments.iter())
    {
        for att in &seg.attachments {
            let is_data_uri = att
                .uri
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("data:"));
            if !is_data_uri {
                continue;
            }
            let is_data_image = att
                .uri
                .get(..11)
                .is_some_and(|p| p.eq_ignore_ascii_case("data:image/"));
            if !att.is_image() && !is_data_image {
                continue;
            }
            if att.parse_inline_image_base64().is_none() {
                if is_oversized_inline_image(&att.uri) {
                    return Err(GatewayError::InvalidConfig(format!(
                        "inline image attachment '{}' exceeds maximum allowed size of {} bytes",
                        att.id, MAX_INLINE_IMAGE_BYTES
                    )));
                }
                return Err(GatewayError::InvalidConfig(format!(
                    "invalid inline image attachment '{}': unsupported image media type or malformed base64",
                    att.id
                )));
            }
        }
    }
    Ok(())
}

fn is_oversized_inline_image(uri: &str) -> bool {
    let Some(comma_idx) = uri.find(',') else {
        return false;
    };
    let Some(meta) = uri.get(5..comma_idx) else {
        return false;
    };
    let Some(mime) = meta.strip_suffix(";base64") else {
        return false;
    };
    if !matches!(mime, "image/png" | "image/jpeg" | "image/webp") {
        return false;
    }
    let b64 = &uri[comma_idx + 1..];
    if b64.is_empty() {
        return false;
    }
    let estimated_bytes = (b64.len() / 4).saturating_mul(3);
    if estimated_bytes > MAX_INLINE_IMAGE_BYTES.saturating_add(2) {
        return true;
    }
    base64_decode(b64).is_ok_and(|decoded| decoded.len() > MAX_INLINE_IMAGE_BYTES)
}

/// Validates and parses an optional tool call index field against [`MAX_TOOL_CALL_INDEX`].
pub(crate) fn parse_tool_index(
    val: Option<&Value>,
    default_idx: usize,
    field_name: &str,
) -> Result<usize, GatewayError> {
    let Some(val) = val else {
        return Ok(default_idx);
    };
    if val.is_null() {
        return Ok(default_idx);
    }
    let Some(raw) = val.as_u64() else {
        return Err(GatewayError::Decode(format!(
            "invalid tool call {field_name}: expected non-negative integer"
        )));
    };
    if raw > MAX_TOOL_CALL_INDEX as u64 {
        return Err(GatewayError::Decode(format!(
            "tool call {field_name} {raw} exceeds maximum allowed index {MAX_TOOL_CALL_INDEX}"
        )));
    }
    Ok(raw as usize)
}

/// Parses a buffered tool-call argument JSON string and enforces that it is a JSON object.
pub(crate) fn parse_tool_arguments_object(
    raw: &str,
    tool_name: &str,
) -> Result<Value, GatewayError> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    let parsed: Value = serde_json::from_str(raw).map_err(|err| {
        GatewayError::Decode(format!(
            "malformed tool call arguments for '{tool_name}': {err}"
        ))
    })?;
    if !parsed.is_object() {
        return Err(GatewayError::Decode(format!(
            "malformed tool call arguments for '{tool_name}': expected JSON object"
        )));
    }
    Ok(parsed)
}

/// Parses an optional `u64` field from a JSON object, flagging non-null invalid values.
pub(crate) fn parse_optional_u64(
    map: &Map<String, Value>,
    key: &str,
    invalid_observed: &mut bool,
) -> Option<u64> {
    let val = map.get(key)?;
    if val.is_null() {
        return None;
    }
    match val.as_u64() {
        Some(n) => Some(n),
        None => {
            *invalid_observed = true;
            None
        }
    }
}

/// Parses a nested optional `u64` field from a JSON object, flagging non-null invalid values.
pub(crate) fn parse_nested_u64(
    map: &Map<String, Value>,
    parent_key: &str,
    child_key: &str,
    invalid_observed: &mut bool,
) -> Option<u64> {
    let parent = map.get(parent_key)?;
    if parent.is_null() {
        return None;
    }
    let Some(parent_obj) = parent.as_object() else {
        *invalid_observed = true;
        return None;
    };
    parse_optional_u64(parent_obj, child_key, invalid_observed)
}

/// Accumulated token usage across fragmented SSE chunks with strict validity tracking.
#[derive(Debug, Default)]
pub(crate) struct UsageAccum {
    pub(crate) total_input_tokens: Option<u64>,
    pub(crate) cached_input_tokens: Option<u64>,
    pub(crate) uncached_input_tokens: Option<u64>,
    pub(crate) cache_creation_input_tokens: Option<u64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) reasoning_tokens: Option<u64>,
    pub(crate) invalid_observed: bool,
}

impl UsageAccum {
    pub(crate) fn mark_invalid(&mut self) {
        self.invalid_observed = true;
    }

    /// Finalizes accumulated usage into an honest [`ProviderUsageReceipt`].
    ///
    /// Missing, invalid, overflowing, or inconsistent usage strictly yields all-`None`
    /// counts with [`UsageProvenance::EstimatedUnavailable`] and `raw_source: None`.
    pub(crate) fn finalize(
        self,
        expected_provenance: UsageProvenance,
        protocol_tag: &str,
        provider_id: &str,
        sum_anthropic_input: bool,
    ) -> ProviderUsageReceipt {
        if self.invalid_observed {
            return unavailable_receipt();
        }

        let (total_input_tokens, uncached_input_tokens) = if sum_anthropic_input {
            let total = match self.uncached_input_tokens {
                Some(uncached) => {
                    let Some(sum) = uncached
                        .checked_add(self.cached_input_tokens.unwrap_or(0))
                        .and_then(|s| s.checked_add(self.cache_creation_input_tokens.unwrap_or(0)))
                    else {
                        return unavailable_receipt();
                    };
                    Some(sum)
                }
                None => None,
            };
            (total, self.uncached_input_tokens)
        } else {
            let uncached = match (self.total_input_tokens, self.cached_input_tokens) {
                (Some(total), Some(cached)) => {
                    let Some(diff) = total.checked_sub(cached) else {
                        return unavailable_receipt();
                    };
                    Some(diff)
                }
                _ => None,
            };
            (self.total_input_tokens, uncached)
        };

        let has_any_usage = total_input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cached_input_tokens.is_some()
            || uncached_input_tokens.is_some()
            || self.cache_creation_input_tokens.is_some()
            || self.reasoning_tokens.is_some();

        if !has_any_usage {
            return unavailable_receipt();
        }

        let raw_source = match self.reasoning_tokens {
            Some(rt) => Some(format!(
                "{protocol_tag}:{provider_id}{REASONING_TOKENS_TAG}{rt}"
            )),
            None => Some(format!("{protocol_tag}:{provider_id}")),
        };

        ProviderUsageReceipt {
            total_input_tokens,
            cached_input_tokens: self.cached_input_tokens,
            uncached_input_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            output_tokens: self.output_tokens,
            provenance: expected_provenance,
            raw_source,
        }
    }
}

pub(crate) fn unavailable_receipt() -> ProviderUsageReceipt {
    ProviderUsageReceipt {
        total_input_tokens: None,
        cached_input_tokens: None,
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: None,
        provenance: UsageProvenance::EstimatedUnavailable,
        raw_source: None,
    }
}

/// Extracts provider-reported reasoning/thinking token counts encoded in `receipt.raw_source`.
#[must_use]
pub fn extract_reasoning_tokens(receipt: &ProviderUsageReceipt) -> Option<u64> {
    let raw = receipt.raw_source.as_deref()?;
    let idx = raw.rfind(REASONING_TOKENS_TAG)?;
    let tail = &raw[idx + REASONING_TOKENS_TAG.len()..];
    let digits = tail.split(';').next().unwrap_or(tail);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// Recursively canonicalizes JSON objects so all keys are emitted in lexicographical order.
pub(crate) fn canonicalize_json_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::with_capacity(map.len());
            for key in keys {
                sorted.insert(key.clone(), canonicalize_json_value(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json_value).collect()),
        other => other.clone(),
    }
}

/// Returns tool schema references sorted deterministically by `(name, description, canonical_schema)`.
pub(crate) fn sort_tools_deterministically(schemas: &[ToolSchema]) -> Vec<&ToolSchema> {
    let mut keyed: Vec<(&ToolSchema, Value, String)> = schemas
        .iter()
        .map(|s| {
            let canon = canonicalize_json_value(&s.input_schema);
            let canon_str = serde_json::to_string(&canon).unwrap_or_default();
            (s, canon, canon_str)
        })
        .collect();
    keyed.sort_by(|a, b| {
        (&a.0.name, &a.0.description, &a.2).cmp(&(&b.0.name, &b.0.description, &b.2))
    });
    keyed.into_iter().map(|(s, _, _)| s).collect()
}

fn find_dsml_tag_start(s: &str) -> Option<(usize, usize)> {
    let mut off = 0usize;
    while let Some(rel) = s[off..].find('<') {
        let pos = off + rel;
        let a = &s[pos + 1..];
        let sl = a.strip_prefix('/').unwrap_or(a);
        if let Some(ap) = sl.strip_prefix('｜').or_else(|| sl.strip_prefix('|'))
            && ap.get(..4).is_some_and(|t| t.eq_ignore_ascii_case("dsml"))
        {
            let rest = &ap[4..];
            let tp = rest
                .strip_prefix('｜')
                .or_else(|| rest.strip_prefix('|'))
                .map_or(0, |r| rest.len() - r.len());
            return Some((pos, pos + 1 + (a.len() - ap.len()) + 4 + tp));
        }
        off = pos + 1;
    }
    None
}

fn has_unclosed_dsml_tag(mut s: &str) -> bool {
    while let Some((_, end)) = find_dsml_tag_start(s) {
        let Some(gt) = s[end..].find('>') else {
            return true;
        };
        s = &s[end + gt + 1..];
    }
    false
}

fn extract_dsml_invoke_name(body: &str) -> Option<&str> {
    let t = body.trim_start();
    if !t.get(..6).is_some_and(|w| w.eq_ignore_ascii_case("invoke"))
        || !t[6..].starts_with(char::is_whitespace)
    {
        return None;
    }
    let val = t[6..].get(t[6..].to_ascii_lowercase().find("name=")? + 5..)?;
    let q = val.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = &val[q.len_utf8()..];
    let name = &inner[..inner.find(q)?];
    (!name.trim().is_empty()).then_some(name)
}

fn strip_ctl_trim(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{200B}'..='\u{200D}' | '\u{FEFF}'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Strips DeepSeek DSML tags, control/zero-width chars, and surrounding whitespace.
pub(crate) fn sanitize_tool_name(raw: &str) -> String {
    let (mut out, mut fallback, mut rest) = (String::with_capacity(raw.len()), None, raw);
    while let Some((start, end)) = find_dsml_tag_start(rest) {
        out.push_str(&rest[..start]);
        let after = &rest[end..];
        let (body, next) = after
            .find('>')
            .map_or((after, ""), |gt| (&after[..gt], &after[gt + 1..]));
        if !rest[start..end].starts_with("</") && fallback.is_none() {
            fallback = extract_dsml_invoke_name(body);
        }
        rest = next;
    }
    out.push_str(rest);
    let clean = strip_ctl_trim(&out);
    if clean.is_empty() {
        fallback.map(strip_ctl_trim).unwrap_or_default()
    } else {
        clean
    }
}

/// Merges streamed tool-name chunks while deduping repeats/prefixes and keeping split DSML tags.
pub(crate) fn merge_stream_tool_name(current: &mut String, incoming: &str) {
    if incoming.is_empty() {
        return;
    }
    if current.is_empty() || has_unclosed_dsml_tag(current) {
        current.push_str(incoming);
        return;
    }
    let (cur, inc) = (sanitize_tool_name(current), sanitize_tool_name(incoming));
    if inc.is_empty() {
        if cur.is_empty() && has_unclosed_dsml_tag(incoming) {
            current.push_str(incoming);
        }
    } else if cur.is_empty() || (inc.starts_with(&cur) && cur != inc) {
        *current = incoming.to_string();
    } else if cur != inc && !cur.starts_with(&inc) {
        current.push_str(incoming);
    }
}

#[cfg(test)]
mod tests {
    use axon_protocol::{
        AttachmentRef, CanonicalSegment, PromptPlan, SegmentKind, SessionMode, TrustTier,
    };
    use uuid::Uuid;

    use super::validate_inline_image_attachments;

    fn plan_with_uri(media_type: &str, uri: &str) -> PromptPlan {
        PromptPlan {
            plan_id: Uuid::new_v4(),
            session_id: "sess-utf8".to_string(),
            session_mode: SessionMode::ColdStart,
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            stable_prefix_segments: vec![CanonicalSegment::new(
                "s1",
                SegmentKind::UserMessage,
                TrustTier::User,
                false,
                "hi",
                vec![AttachmentRef {
                    id: "att-1".to_string(),
                    media_type: media_type.to_string(),
                    sha256: "0".repeat(64),
                    byte_len: 1,
                    uri: uri.to_string(),
                    trust_tier: TrustTier::User,
                    label: None,
                }],
            )],
            dynamic_suffix_segments: vec![],
            active_tools: vec![],
            prefix_bytes: 2,
            prefix_sha256: "0".repeat(64),
            plan_fingerprint: "0".repeat(64),
            compile_duration_us: 0,
            reused_from_plan_id: None,
        }
    }

    #[test]
    fn validate_inline_image_handles_multibyte_utf8_uris_without_panic() {
        for uri in [
            "abc\u{4E2D}",
            "ab\u{4E2D}c",
            "data:abc\u{4E2D}",
            "data:abcd\u{4E2D}",
            "DATA:abcd\u{4E2D}",
            "\u{4E2D}\u{4E2D}\u{4E2D}\u{4E2D}",
        ] {
            let plan = plan_with_uri("text/plain", uri);
            assert!(
                validate_inline_image_attachments(&plan).is_ok(),
                "uri={uri:?}"
            );
        }

        // Non-ASCII data: URI marked as image/* must fail cleanly without panicking.
        let img_plan = plan_with_uri("image/png", "data:abcd\u{4E2D}");
        assert!(validate_inline_image_attachments(&img_plan).is_err());

        // Uppercase DATA: prefix with comma must not panic in oversize check either.
        let upper_img = plan_with_uri("image/png", "DATA:image/png;base64,!!!");
        assert!(validate_inline_image_attachments(&upper_img).is_err());
    }
}
