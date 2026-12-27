//! Per-model profile overrides (reasoning effort, context window, extra headers, proxy URL).

use std::collections::BTreeMap;

use axon_protocol::context_meter::{ReasoningEffortLevel, sanitize_extra_headers};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::SomaError;

/// Per-(provider, model) configuration profile for reasoning, context window, headers, and proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfileV1 {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
}

impl ModelProfileV1 {
    /// Validates identifiers, context window bounds, extra headers, and optional proxy URL.
    pub fn validate(&self) -> Result<(), SomaError> {
        if self.provider_id.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "model profile provider_id must not be empty".to_string(),
            ));
        }
        if self.model_id.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "model profile model_id must not be empty".to_string(),
            ));
        }
        if self.context_window_tokens == Some(0) {
            return Err(SomaError::InvalidRequest(
                "model profile context_window_tokens must be greater than 0".to_string(),
            ));
        }
        sanitize_extra_headers(&self.extra_headers).map_err(SomaError::InvalidRequest)?;

        if let Some(ref raw_proxy) = self.proxy_url {
            let trimmed = raw_proxy.trim();
            if !trimmed.is_empty() {
                let parsed = Url::parse(trimmed).map_err(|err| {
                    SomaError::InvalidRequest(format!(
                        "invalid model profile proxy_url '{trimmed}': {err}"
                    ))
                })?;
                if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
                    return Err(SomaError::InvalidRequest(format!(
                        "unsupported model profile proxy_url scheme '{}'",
                        parsed.scheme()
                    )));
                }
                if parsed.host_str().is_none() {
                    return Err(SomaError::InvalidRequest(
                        "model profile proxy_url must include a host".to_string(),
                    ));
                }
            }
        }

        Ok(())
    }

    fn normalized(mut self) -> Result<Self, SomaError> {
        self.validate()?;
        self.provider_id = self.provider_id.trim().to_string();
        self.model_id = self.model_id.trim().to_string();
        self.extra_headers =
            sanitize_extra_headers(&self.extra_headers).map_err(SomaError::InvalidRequest)?;
        self.proxy_url = self
            .proxy_url
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());
        Ok(self)
    }
}

fn matches_key(profile: &ModelProfileV1, provider_id: &str, model_id: &str) -> bool {
    profile
        .provider_id
        .trim()
        .eq_ignore_ascii_case(provider_id.trim())
        && profile
            .model_id
            .trim()
            .eq_ignore_ascii_case(model_id.trim())
}

/// Finds a model profile matching `(provider_id, model_id)` case-insensitively.
#[must_use]
pub fn find_model_profile<'a>(
    profiles: &'a [ModelProfileV1],
    provider_id: &str,
    model_id: &str,
) -> Option<&'a ModelProfileV1> {
    profiles
        .iter()
        .find(|p| matches_key(p, provider_id, model_id))
}

/// Validates and inserts or replaces a model profile keyed by `(provider_id, model_id)`.
pub fn upsert_model_profile(
    profiles: &mut Vec<ModelProfileV1>,
    profile: ModelProfileV1,
) -> Result<(), SomaError> {
    let normalized = profile.normalized()?;
    if let Some(existing) = profiles
        .iter_mut()
        .find(|p| matches_key(p, &normalized.provider_id, &normalized.model_id))
    {
        *existing = normalized;
    } else {
        profiles.push(normalized);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> ModelProfileV1 {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("X-Title".to_string(), "Axon Soma".to_string());
        ModelProfileV1 {
            provider_id: "openai".to_string(),
            model_id: "o3-mini".to_string(),
            reasoning_effort: Some(ReasoningEffortLevel::High),
            context_window_tokens: Some(200_000),
            extra_headers,
            proxy_url: Some("http://127.0.0.1:7890".to_string()),
        }
    }

    #[test]
    fn model_profile_serde_roundtrip_and_defaults() {
        let minimal: ModelProfileV1 =
            serde_json::from_str(r#"{"provider_id":"anthropic","model_id":"claude-sonnet-4-5"}"#)
                .expect("deserialize minimal");
        assert_eq!(minimal.reasoning_effort, None);
        assert_eq!(minimal.context_window_tokens, None);
        assert!(minimal.extra_headers.is_empty());
        assert_eq!(minimal.proxy_url, None);

        let full = sample_profile();
        let json = serde_json::to_string(&full).expect("serialize full");
        let back: ModelProfileV1 = serde_json::from_str(&json).expect("deserialize full");
        assert_eq!(back, full);
    }

    #[test]
    fn model_profile_validation_enforces_invariants() {
        assert!(sample_profile().validate().is_ok());

        let mut bad_provider = sample_profile();
        bad_provider.provider_id = "  ".to_string();
        assert!(bad_provider.validate().is_err());

        let mut bad_model = sample_profile();
        bad_model.model_id.clear();
        assert!(bad_model.validate().is_err());

        let mut zero_ctx = sample_profile();
        zero_ctx.context_window_tokens = Some(0);
        assert!(zero_ctx.validate().is_err());

        let mut forbidden_hdr = sample_profile();
        forbidden_hdr
            .extra_headers
            .insert("Authorization".to_string(), "Bearer sk-123".to_string());
        assert!(forbidden_hdr.validate().is_err());

        let mut bad_proxy = sample_profile();
        bad_proxy.proxy_url = Some("ftp://proxy.local:21".to_string());
        assert!(bad_proxy.validate().is_err());

        let mut socks_proxy = sample_profile();
        socks_proxy.proxy_url = Some("socks5h://127.0.0.1:1080".to_string());
        assert!(socks_proxy.validate().is_ok());
    }

    #[test]
    fn find_and_upsert_model_profile_replaces_case_insensitively() {
        let mut profiles = Vec::new();
        upsert_model_profile(&mut profiles, sample_profile()).expect("insert");
        assert_eq!(profiles.len(), 1);
        assert!(find_model_profile(&profiles, "OPENAI", "O3-MINI").is_some());

        let updated = ModelProfileV1 {
            provider_id: " OpenAI ".to_string(),
            model_id: " o3-mini ".to_string(),
            reasoning_effort: Some(ReasoningEffortLevel::XHigh),
            context_window_tokens: Some(256_000),
            extra_headers: BTreeMap::new(),
            proxy_url: Some("  ".to_string()),
        };
        upsert_model_profile(&mut profiles, updated).expect("update");
        assert_eq!(profiles.len(), 1);
        let found = find_model_profile(&profiles, "openai", "o3-mini").expect("found");
        assert_eq!(found.reasoning_effort, Some(ReasoningEffortLevel::XHigh));
        assert_eq!(found.context_window_tokens, Some(256_000));
        assert_eq!(found.proxy_url, None);

        let mut invalid = sample_profile();
        invalid
            .extra_headers
            .insert("x-api-key".to_string(), "bad".to_string());
        assert!(upsert_model_profile(&mut profiles, invalid).is_err());
        assert_eq!(profiles.len(), 1);
    }
}
