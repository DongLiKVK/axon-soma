use serde::{Deserialize, Serialize};

/// Provenance tag preventing simulated or estimated usage from mixing with real billing receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageProvenance {
    RealProviderReceipt,
    SimulatedMockServer,
    EstimatedUnavailable,
}

/// Provider token usage receipt; missing fields remain `None` rather than defaulting to `0`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsageReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    pub provenance: UsageProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_source: Option<String>,
}

/// Individual prompt-cache capability probe observation.
///
/// `observed == None` represents an unprobed or unknown capability, distinct from
/// `observed == Some(serde_json::Value::Bool(false))` which represents a verified unsupported probe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeObservation {
    pub probe_name: String,
    pub observed: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub provenance: UsageProvenance,
}

impl ProbeObservation {
    /// Creates an unknown/unprobed observation (`observed = None`).
    #[must_use]
    pub fn unknown(probe_name: impl Into<String>, provenance: UsageProvenance) -> Self {
        Self {
            probe_name: probe_name.into(),
            observed: None,
            observed_latency_ms: None,
            detail: None,
            provenance,
        }
    }

    /// Creates a verified boolean observation (`Some(true)` or `Some(false)`).
    #[must_use]
    pub fn bool_probe(
        probe_name: impl Into<String>,
        supported: bool,
        provenance: UsageProvenance,
    ) -> Self {
        Self {
            probe_name: probe_name.into(),
            observed: Some(serde_json::Value::Bool(supported)),
            observed_latency_ms: None,
            detail: None,
            provenance,
        }
    }

    /// Creates a verified numeric (`u64`) observation.
    #[must_use]
    pub fn u64_probe(
        probe_name: impl Into<String>,
        value: u64,
        provenance: UsageProvenance,
    ) -> Self {
        Self {
            probe_name: probe_name.into(),
            observed: Some(serde_json::Value::from(value)),
            observed_latency_ms: None,
            detail: None,
            provenance,
        }
    }

    /// Returns `true` when this probe has not been verified (`observed` is `None`).
    #[must_use]
    pub fn is_unknown(&self) -> bool {
        self.observed.is_none()
    }

    /// Returns `true` when this probe was explicitly verified as unsupported (`Some(false)`).
    #[must_use]
    pub fn is_verified_unsupported(&self) -> bool {
        self.observed == Some(serde_json::Value::Bool(false))
    }
}

/// 6-item prompt-cache capability probe matrix plus raw probe evidence.
///
/// Every capability field uses `Option<_>` so `None` (unprobed/unknown) is strictly
/// distinct from `Some(false)` (verified unsupported).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub supports_prefix_cache: Option<bool>,
    pub cache_ttl_secs: Option<u64>,
    pub min_cacheable_prefix_tokens: Option<u64>,
    pub requires_request_affinity: Option<bool>,
    pub supports_cached_usage_receipt: Option<bool>,
    pub invalidates_on_model_switch: Option<bool>,
    #[serde(default)]
    pub probe_evidence: Vec<ProbeObservation>,
}

impl ProviderCapabilities {
    /// Canonical JSON field names for the 6 prompt-cache capability probes.
    pub const PROBE_FIELD_NAMES: [&str; 6] = [
        "supports_prefix_cache",
        "cache_ttl_secs",
        "min_cacheable_prefix_tokens",
        "requires_request_affinity",
        "supports_cached_usage_receipt",
        "invalidates_on_model_switch",
    ];
}

/// Accounting semantics for how a context window budget interacts with peer usage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextWindowSemantics {
    #[default]
    Independent,
    Shared,
}

/// Effective context window budget splitting provider-reported limits from user-configured caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextWindowBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_context_window_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    pub default_context_window_tokens: u64,
    #[serde(default)]
    pub semantics: ContextWindowSemantics,
}

impl Default for ContextWindowBudget {
    fn default() -> Self {
        Self {
            reported_context_window_tokens: None,
            context_window_tokens: None,
            default_context_window_tokens: 128_000,
            semantics: ContextWindowSemantics::Independent,
        }
    }
}

impl ContextWindowBudget {
    /// Creates a new [`ContextWindowBudget`] with the given fallback default window size.
    #[must_use]
    pub fn new(default_context_window_tokens: u64) -> Self {
        Self {
            reported_context_window_tokens: None,
            context_window_tokens: None,
            default_context_window_tokens,
            semantics: ContextWindowSemantics::Independent,
        }
    }

    /// Computes the effective context window size in tokens.
    ///
    /// Uses `reported_context_window_tokens` when positive, otherwise falls back to
    /// `default_context_window_tokens.max(1)`. When a positive user cap
    /// (`context_window_tokens`) is configured, the result is clamped to that cap.
    #[must_use]
    pub fn effective_window_tokens(&self) -> u64 {
        let base = self
            .reported_context_window_tokens
            .filter(|&v| v > 0)
            .unwrap_or(self.default_context_window_tokens.max(1));
        if let Some(cap) = self.context_window_tokens.filter(|&v| v > 0) {
            cap.min(base)
        } else {
            base
        }
    }

    /// Computes the remaining budget available given `shared_peer_tokens` consumed by peers.
    #[must_use]
    pub fn effective_budget_for_usage(&self, shared_peer_tokens: u64) -> u64 {
        match self.semantics {
            ContextWindowSemantics::Independent => self.effective_window_tokens(),
            ContextWindowSemantics::Shared => self
                .effective_window_tokens()
                .saturating_sub(shared_peer_tokens),
        }
    }

    /// Sets or clears the user working budget cap (`None` or `Some(0)` clears the cap).
    pub fn set_user_context_window(&mut self, cap: Option<u64>) {
        self.context_window_tokens = cap.filter(|&v| v > 0);
    }

    /// Sets or clears the provider-reported context window (`None` or `Some(0)` clears it).
    pub fn set_reported_context_window(&mut self, reported: Option<u64>) {
        self.reported_context_window_tokens = reported.filter(|&v| v > 0);
    }
}

/// Exact identity key binding a prefix token calibration to a specific prompt prefix state.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrefixCalibrationIdentity {
    pub generation: u64,
    pub prefix_sha256: String,
    pub prefix_segment_count: usize,
    pub tools_sha256: String,
    pub media_sha256: String,
    pub model_id: String,
    pub provider_id: String,
}

const fn default_calibration_headroom_pct() -> u8 {
    10
}

/// Settled prefix input token count with configurable safety headroom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixUsageCalibration {
    pub identity: PrefixCalibrationIdentity,
    pub settled_input_tokens: u64,
    #[serde(default = "default_calibration_headroom_pct")]
    pub headroom_pct: u8,
}

impl PrefixUsageCalibration {
    /// Creates a new [`PrefixUsageCalibration`] with the default 10% headroom.
    #[must_use]
    pub fn new(identity: PrefixCalibrationIdentity, settled_input_tokens: u64) -> Self {
        Self {
            identity,
            settled_input_tokens,
            headroom_pct: default_calibration_headroom_pct(),
        }
    }

    /// Returns the calibrated prefix token count including ceiling-rounded headroom.
    #[must_use]
    pub fn calibrated_prefix_tokens(&self) -> u64 {
        let headroom = self
            .settled_input_tokens
            .saturating_mul(u64::from(self.headroom_pct))
            .div_ceil(100);
        self.settled_input_tokens.saturating_add(headroom)
    }

    /// Returns `true` iff this calibration matches `current` across every identity field.
    #[must_use]
    pub fn matches(&self, current: &PrefixCalibrationIdentity) -> bool {
        &self.identity == current
    }
}
