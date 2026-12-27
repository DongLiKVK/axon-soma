//! Reasoning effort levels, context occupancy breakdown DTOs, and extra-header sanitization.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Canonical reasoning effort levels across supported LLM providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffortLevel {
    None,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh", alias = "x_high")]
    XHigh,
}

impl ReasoningEffortLevel {
    /// Returns the canonical wire/config string for this reasoning effort level.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    /// Parses a reasoning effort level from a case-insensitive string.
    #[must_use]
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x_high" | "x-high" => Some(Self::XHigh),
            _ => None,
        }
    }

    /// Maps this reasoning effort level to a default thinking token budget for providers
    /// that express thinking depth as a token budget (e.g. Anthropic / Gemini).
    #[must_use]
    pub const fn default_thinking_budget_tokens(self) -> Option<u64> {
        match self {
            Self::None => None,
            Self::Low => Some(1_024),
            Self::Medium => Some(4_096),
            Self::High => Some(16_384),
            Self::XHigh => Some(32_768),
        }
    }

    /// Parses an optional effort string and returns its default thinking token budget.
    #[must_use]
    pub fn budget_for_effort(value: Option<&str>) -> Option<u64> {
        value
            .and_then(Self::parse_str)
            .and_then(Self::default_thinking_budget_tokens)
    }
}

/// Structured context-window occupancy breakdown for a turn or session.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ContextOccupancyBreakdown {
    pub context_window_tokens: u64,
    pub used_tokens: u64,
    pub occupancy_pct: f32,
    pub system_tokens: u64,
    pub tools_tokens: u64,
    pub messages_tokens: u64,
    pub memory_tokens: u64,
    pub compaction_recommended: bool,
}

impl ContextOccupancyBreakdown {
    /// Computes a zero-safe, saturating context occupancy breakdown with clamped percentage.
    #[must_use]
    pub fn compute(
        context_window_tokens: u64,
        system_tokens: u64,
        tools_tokens: u64,
        messages_tokens: u64,
        memory_tokens: u64,
        recommend_threshold_pct: f32,
    ) -> Self {
        let used_tokens = system_tokens
            .saturating_add(tools_tokens)
            .saturating_add(messages_tokens)
            .saturating_add(memory_tokens);

        let occupancy_pct = if context_window_tokens == 0 {
            0.0
        } else {
            let pct = (used_tokens as f64 / context_window_tokens as f64) * 100.0;
            (pct as f32).clamp(0.0, 100.0)
        };

        let threshold = if recommend_threshold_pct.is_finite() {
            recommend_threshold_pct.clamp(0.0, 100.0)
        } else {
            100.0
        };
        let compaction_recommended = context_window_tokens > 0 && occupancy_pct >= threshold;

        Self {
            context_window_tokens,
            used_tokens,
            occupancy_pct,
            system_tokens,
            tools_tokens,
            messages_tokens,
            memory_tokens,
            compaction_recommended,
        }
    }
}

/// Lowercase HTTP header names that must never be overridden via user extra headers.
pub const FORBIDDEN_EXTRA_HEADERS: &[&str] = &[
    "authorization",
    "host",
    "content-length",
    "cookie",
    "transfer-encoding",
    "x-api-key",
    "x-goog-api-key",
];

fn is_valid_header_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn contains_crlf_or_nul(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
}

fn has_invalid_header_value_byte(s: &str) -> bool {
    s.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

/// Validates and sanitizes custom HTTP extra headers, rejecting security-sensitive headers,
/// empty or malformed header names, and CR/LF or control-character injection.
pub fn sanitize_extra_headers(
    headers: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut sanitized = BTreeMap::new();
    let mut seen_lower = BTreeSet::new();

    for (raw_name, raw_value) in headers {
        if contains_crlf_or_nul(raw_name) {
            return Err("extra header name contains forbidden CR/LF or NUL byte".to_string());
        }
        if contains_crlf_or_nul(raw_value) {
            return Err(format!(
                "extra header '{}' value contains forbidden CR/LF or NUL byte",
                raw_name.trim()
            ));
        }

        let name = raw_name.trim();
        if name.is_empty() {
            return Err("extra header name must not be empty".to_string());
        }
        if !name.bytes().all(is_valid_header_name_byte) {
            return Err(format!("invalid HTTP header name: '{name}'"));
        }

        let lower = name.to_ascii_lowercase();
        if FORBIDDEN_EXTRA_HEADERS.contains(&lower.as_str()) {
            return Err(format!("forbidden extra header: '{name}'"));
        }
        if !seen_lower.insert(lower) {
            return Err(format!("duplicate extra header name: '{name}'"));
        }

        let value = raw_value.trim();
        if has_invalid_header_value_byte(value) {
            return Err(format!(
                "extra header '{name}' value contains invalid control characters"
            ));
        }

        sanitized.insert(name.to_string(), value.to_string());
    }

    Ok(sanitized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_effort_roundtrip_and_parsing() {
        let cases = [
            (ReasoningEffortLevel::None, "none", None),
            (ReasoningEffortLevel::Low, "low", Some(1_024)),
            (ReasoningEffortLevel::Medium, "medium", Some(4_096)),
            (ReasoningEffortLevel::High, "high", Some(16_384)),
            (ReasoningEffortLevel::XHigh, "xhigh", Some(32_768)),
        ];
        for (level, expected_str, expected_budget) in cases {
            assert_eq!(level.as_str(), expected_str);
            assert_eq!(ReasoningEffortLevel::parse_str(expected_str), Some(level));
            assert_eq!(
                ReasoningEffortLevel::parse_str(&format!("  {}  ", expected_str.to_uppercase())),
                Some(level)
            );
            assert_eq!(level.default_thinking_budget_tokens(), expected_budget);

            let json = serde_json::to_string(&level).expect("serialize");
            assert_eq!(json, format!("\"{expected_str}\""));
            let back: ReasoningEffortLevel = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, level);
        }

        assert_eq!(
            ReasoningEffortLevel::parse_str("x_high"),
            Some(ReasoningEffortLevel::XHigh)
        );
        let alias_back: ReasoningEffortLevel =
            serde_json::from_str("\"x_high\"").expect("deserialize x_high alias");
        assert_eq!(alias_back, ReasoningEffortLevel::XHigh);
        assert_eq!(ReasoningEffortLevel::parse_str("ultra"), None);
    }

    #[test]
    fn context_occupancy_breakdown_handles_zero_saturation_and_threshold() {
        let zero = ContextOccupancyBreakdown::compute(0, 100, 50, 200, 10, 80.0);
        assert_eq!(zero.used_tokens, 360);
        assert_eq!(zero.occupancy_pct, 0.0);
        assert!(!zero.compaction_recommended);

        let normal = ContextOccupancyBreakdown::compute(1_000, 200, 100, 450, 50, 80.0);
        assert_eq!(normal.used_tokens, 800);
        assert!((normal.occupancy_pct - 80.0).abs() < 0.01);
        assert!(normal.compaction_recommended);

        let below = ContextOccupancyBreakdown::compute(1_000, 200, 100, 400, 50, 80.0);
        assert_eq!(below.used_tokens, 750);
        assert!(!below.compaction_recommended);

        let overflow = ContextOccupancyBreakdown::compute(100, u64::MAX, 50, 10, 5, 50.0);
        assert_eq!(overflow.used_tokens, u64::MAX);
        assert_eq!(overflow.occupancy_pct, 100.0);
        assert!(overflow.compaction_recommended);
    }

    #[test]
    fn sanitize_extra_headers_allows_safe_and_rejects_forbidden_or_injected() {
        let mut ok_headers = BTreeMap::new();
        ok_headers.insert(" X-Title ".to_string(), " Axon Soma ".to_string());
        ok_headers.insert(
            "HTTP-Referer".to_string(),
            "https://axonsoma.com".to_string(),
        );
        let cleaned = sanitize_extra_headers(&ok_headers).expect("valid headers");
        assert_eq!(
            cleaned.get("X-Title").map(String::as_str),
            Some("Axon Soma")
        );
        assert_eq!(
            cleaned.get("HTTP-Referer").map(String::as_str),
            Some("https://axonsoma.com")
        );

        for forbidden in FORBIDDEN_EXTRA_HEADERS {
            let mut bad = BTreeMap::new();
            bad.insert(forbidden.to_ascii_uppercase(), "secret".to_string());
            assert!(
                sanitize_extra_headers(&bad).is_err(),
                "expected forbidden header '{forbidden}' to be rejected"
            );
        }

        for (k, v) in [
            ("", "val"),
            ("   ", "val"),
            ("Bad Header", "val"),
            ("Bad:Header", "val"),
            ("X-Test\r\nInjected", "val"),
            ("X-Test", "ok\r\nEvil: 1"),
            ("X-Test", "ok\nEvil: 1"),
        ] {
            let mut bad = BTreeMap::new();
            bad.insert(k.to_string(), v.to_string());
            assert!(
                sanitize_extra_headers(&bad).is_err(),
                "expected invalid header ({k:?}, {v:?}) to be rejected"
            );
        }

        let mut dup = BTreeMap::new();
        dup.insert("X-Custom".to_string(), "a".to_string());
        dup.insert("x-custom".to_string(), "b".to_string());
        assert!(sanitize_extra_headers(&dup).is_err());
    }
}
