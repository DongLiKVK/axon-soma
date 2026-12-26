use std::collections::BTreeMap;

use axon_protocol::{ProviderUsageReceipt, UsageProvenance};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{CallUsageRecord, ModelCachePricing};

/// Errors produced while loading, validating, or applying model pricing entries.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PricingError {
    #[error("malformed pricing JSON: {0}")]
    MalformedJson(String),
    #[error("invalid price for model '{model_id}': {reason}")]
    InvalidPrice { model_id: String, reason: String },
    #[error("model_id must not be empty")]
    EmptyModelId,
}

/// Public per-1M token USD pricing snapshot for a single model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPriceEntry {
    pub input_per_1m: f64,
    pub cached_input_per_1m: f64,
    pub cache_write_per_1m: f64,
    pub output_per_1m: f64,
}

impl ModelPriceEntry {
    /// Validates that all price rates are finite and non-negative.
    pub fn validate(&self, model_id: &str) -> Result<(), PricingError> {
        let fields = [
            ("input_per_1m", self.input_per_1m),
            ("cached_input_per_1m", self.cached_input_per_1m),
            ("cache_write_per_1m", self.cache_write_per_1m),
            ("output_per_1m", self.output_per_1m),
        ];
        for (name, val) in fields {
            if !val.is_finite() || val < 0.0 {
                return Err(PricingError::InvalidPrice {
                    model_id: model_id.to_string(),
                    reason: format!("{name} must be finite and non-negative, got {val}"),
                });
            }
        }
        Ok(())
    }

    fn compute_cost_usd(&self, tokens: EffectiveBilledTokens) -> Option<f64> {
        let cost = (tokens.uncached_input_tokens as f64 / 1_000_000.0) * self.input_per_1m
            + (tokens.cached_input_tokens as f64 / 1_000_000.0) * self.cached_input_per_1m
            + (tokens.cache_write_tokens as f64 / 1_000_000.0) * self.cache_write_per_1m
            + (tokens.output_tokens as f64 / 1_000_000.0) * self.output_per_1m;
        (cost.is_finite() && cost >= 0.0).then_some(cost)
    }
}

/// Normalized token buckets separated for honest cache-aware billing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveBilledTokens {
    pub uncached_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub total_input_tokens: u64,
    pub effective_total_tokens: u64,
}

impl EffectiveBilledTokens {
    /// Extracts normalized billed token buckets from a [`CallUsageRecord`].
    #[must_use]
    pub fn from_call_record(rec: &CallUsageRecord) -> Self {
        compute_effective_billed_tokens(
            rec.input_tokens,
            rec.cached_input_tokens,
            rec.cache_creation_tokens,
            rec.output_tokens,
        )
    }

    /// Extracts normalized billed token buckets from a [`ProviderUsageReceipt`].
    #[must_use]
    pub fn from_receipt(receipt: &ProviderUsageReceipt) -> Self {
        let total_input = receipt.total_input_tokens.or_else(|| {
            match (
                receipt.uncached_input_tokens,
                receipt.cached_input_tokens,
                receipt.cache_creation_input_tokens,
            ) {
                (None, None, None) => None,
                (u, c, w) => Some(
                    u.unwrap_or(0)
                        .saturating_add(c.unwrap_or(0))
                        .saturating_add(w.unwrap_or(0)),
                ),
            }
        });
        compute_effective_billed_tokens(
            total_input,
            receipt.cached_input_tokens,
            receipt.cache_creation_input_tokens,
            receipt.output_tokens,
        )
    }
}

/// Computes normalized cache-aware token buckets from optional provider counters.
#[must_use]
pub fn compute_effective_billed_tokens(
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
    output_tokens: Option<u64>,
) -> EffectiveBilledTokens {
    let cached = cached_input_tokens.unwrap_or(0);
    let cache_write = cache_creation_tokens.unwrap_or(0);
    let output = output_tokens.unwrap_or(0);
    let cache_sum = cached.saturating_add(cache_write);
    let total_input = input_tokens.unwrap_or(cache_sum);
    let uncached = total_input.saturating_sub(cache_sum);
    let effective_total_tokens = uncached
        .saturating_add(cached)
        .saturating_add(cache_write)
        .saturating_add(output);

    EffectiveBilledTokens {
        uncached_input_tokens: uncached,
        cached_input_tokens: cached,
        cache_write_tokens: cache_write,
        output_tokens: output,
        total_input_tokens: total_input,
        effective_total_tokens,
    }
}

/// Outcome returned by [`crate::BudgetLedger::record_call_usage_priced`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PricedCallOutcome {
    pub effective_tokens: EffectiveBilledTokens,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computed_cost_usd: Option<f64>,
    pub cumulative_real_cost_usd: f64,
    pub hard_cost_limit_tripped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_cost_usd_limit: Option<f64>,
}

/// Model pricing catalog with built-in public rate snapshots and JSON override support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPricingCatalog {
    entries: BTreeMap<String, ModelPriceEntry>,
}

impl Default for ModelPricingCatalog {
    fn default() -> Self {
        Self::builtin()
    }
}

impl ModelPricingCatalog {
    /// Creates an empty pricing catalog.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Creates a catalog pre-populated with mainstream Claude, OpenAI, Gemini, and DeepSeek
    /// public per-1M USD rate snapshots.
    #[must_use]
    pub fn builtin() -> Self {
        let mut entries = BTreeMap::new();
        let mut insert = |id: &str, input: f64, cached: f64, write: f64, output: f64| {
            entries.insert(
                id.to_string(),
                ModelPriceEntry {
                    input_per_1m: input,
                    cached_input_per_1m: cached,
                    cache_write_per_1m: write,
                    output_per_1m: output,
                },
            );
        };

        // Anthropic Claude (USD / 1M tokens)
        insert("claude-opus-4-6", 5.00, 0.50, 6.25, 25.00);
        insert("claude-opus-4-5", 5.00, 0.50, 6.25, 25.00);
        insert("claude-opus-4-1", 15.00, 1.50, 18.75, 75.00);
        insert("claude-opus-4", 15.00, 1.50, 18.75, 75.00);
        insert("claude-sonnet-4-6", 3.00, 0.30, 3.75, 15.00);
        insert("claude-sonnet-4-5", 3.00, 0.30, 3.75, 15.00);
        insert("claude-sonnet-4", 3.00, 0.30, 3.75, 15.00);
        insert("claude-3-7-sonnet", 3.00, 0.30, 3.75, 15.00);
        insert("claude-3-5-sonnet", 3.00, 0.30, 3.75, 15.00);
        insert("claude-haiku-4-5", 1.00, 0.10, 1.25, 5.00);
        insert("claude-3-5-haiku", 0.80, 0.08, 1.00, 4.00);

        // OpenAI (USD / 1M tokens)
        insert("gpt-5.4", 2.50, 0.25, 2.50, 15.00);
        insert("gpt-5.2", 1.75, 0.175, 1.75, 14.00);
        insert("gpt-5", 1.25, 0.125, 1.25, 10.00);
        insert("gpt-5-mini", 0.25, 0.025, 0.25, 2.00);
        insert("gpt-5-nano", 0.05, 0.005, 0.05, 0.40);
        insert("gpt-4.1", 2.00, 0.50, 2.00, 8.00);
        insert("gpt-4.1-mini", 0.40, 0.10, 0.40, 1.60);
        insert("gpt-4o", 2.50, 1.25, 2.50, 10.00);
        insert("gpt-4o-mini", 0.15, 0.075, 0.15, 0.60);
        insert("o3", 2.00, 0.50, 2.00, 8.00);
        insert("o4-mini", 1.10, 0.275, 1.10, 4.40);

        // Google Gemini (USD / 1M tokens)
        insert("gemini-2.5-pro", 1.25, 0.31, 1.25, 10.00);
        insert("gemini-2.5-flash", 0.30, 0.075, 0.30, 2.50);
        insert("gemini-2.5-flash-lite", 0.10, 0.025, 0.10, 0.40);
        insert("gemini-2.0-flash", 0.10, 0.025, 0.10, 0.40);

        // DeepSeek (USD / 1M tokens)
        insert("deepseek-chat", 0.27, 0.07, 0.27, 1.10);
        insert("deepseek-reasoner", 0.55, 0.14, 0.55, 2.19);

        Self { entries }
    }

    /// Returns the number of configured model price entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the catalog contains no model entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns an immutable reference to all normalized catalog entries.
    #[must_use]
    pub fn entries(&self) -> &BTreeMap<String, ModelPriceEntry> {
        &self.entries
    }

    /// Adds or replaces a single validated model pricing entry.
    pub fn with_override(
        mut self,
        model_id: impl Into<String>,
        entry: ModelPriceEntry,
    ) -> Result<Self, PricingError> {
        let normalized = normalize_model_key(&model_id.into())?;
        entry.validate(&normalized)?;
        self.entries.insert(normalized, entry);
        Ok(self)
    }

    /// Applies user JSON overrides from either a flat object (`{"model": {...}}`) or a
    /// wrapper object (`{"models": {"model": {...}}}`). Returns the count of overrides applied.
    pub fn apply_json_overrides(&mut self, json: &str) -> Result<usize, PricingError> {
        let trimmed = json.strip_prefix('\u{feff}').unwrap_or(json).trim();
        if trimmed.is_empty() {
            return Err(PricingError::MalformedJson("empty JSON input".to_string()));
        }

        let value: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| PricingError::MalformedJson(e.to_string()))?;
        let map_val = match value {
            serde_json::Value::Object(mut obj) => {
                if let Some(models) = obj.remove("models")
                    && obj.is_empty()
                {
                    models
                } else {
                    serde_json::Value::Object(obj)
                }
            }
            _ => {
                return Err(PricingError::MalformedJson(
                    "expected a JSON object mapping model IDs to pricing entries".to_string(),
                ));
            }
        };

        let raw_entries: BTreeMap<String, ModelPriceEntry> = serde_json::from_value(map_val)
            .map_err(|e| PricingError::MalformedJson(e.to_string()))?;

        let mut validated = Vec::with_capacity(raw_entries.len());
        for (model_id, entry) in raw_entries {
            let normalized = normalize_model_key(&model_id)?;
            entry.validate(&normalized)?;
            validated.push((normalized, entry));
        }

        let count = validated.len();
        for (model_id, entry) in validated {
            self.entries.insert(model_id, entry);
        }
        Ok(count)
    }

    /// Constructs the built-in catalog with user JSON overrides applied.
    pub fn from_builtin_with_json_overrides(json: &str) -> Result<Self, PricingError> {
        let mut catalog = Self::builtin();
        catalog.apply_json_overrides(json)?;
        Ok(catalog)
    }

    /// Looks up pricing for `model_id` using exact match, vendor/prefix stripping, and
    /// longest versioned-snapshot prefix matching (e.g. `claude-sonnet-4-5-20250929`).
    #[must_use]
    pub fn lookup(&self, model_id: &str) -> Option<&ModelPriceEntry> {
        let lower = model_id.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        if let Some(entry) = self.entries.get(&lower) {
            return Some(entry);
        }

        let stripped = strip_model_namespace(&lower);
        if stripped != lower
            && let Some(entry) = self.entries.get(stripped)
        {
            return Some(entry);
        }

        let mut best: Option<(&str, &ModelPriceEntry)> = None;
        for (key, entry) in &self.entries {
            if let Some(rest) = stripped.strip_prefix(key.as_str())
                && is_snapshot_suffix(rest)
                && best.is_none_or(|(best_key, _)| key.len() > best_key.len())
            {
                best = Some((key.as_str(), entry));
            }
        }
        best.map(|(_, entry)| entry)
    }

    /// Computes USD cost strictly for `RealProviderReceipt` calls matching a known model.
    ///
    /// Returns `None` for `SimulatedMockServer`, `EstimatedUnavailable`, unknown models,
    /// or records where every token count is `None`.
    #[must_use]
    pub fn estimate_call_cost_usd(&self, rec: &CallUsageRecord) -> Option<f64> {
        if rec.provenance != UsageProvenance::RealProviderReceipt {
            return None;
        }
        let has_any_tokens = rec.input_tokens.is_some()
            || rec.cached_input_tokens.is_some()
            || rec.cache_creation_tokens.is_some()
            || rec.output_tokens.is_some();
        if !has_any_tokens {
            return None;
        }
        let entry = self.lookup(&rec.model_id)?;
        let billed = EffectiveBilledTokens::from_call_record(rec);
        entry.compute_cost_usd(billed)
    }

    /// Computes USD cost strictly for non-spoofed `RealProviderReceipt` provider receipts
    /// matching a known model.
    #[must_use]
    pub fn estimate_receipt_cost_usd(
        &self,
        model_id: &str,
        receipt: &ProviderUsageReceipt,
    ) -> Option<f64> {
        if receipt.provenance != UsageProvenance::RealProviderReceipt {
            return None;
        }
        if is_spoofed_raw_source(receipt.raw_source.as_deref()) {
            return None;
        }
        let has_any_tokens = receipt.total_input_tokens.is_some()
            || receipt.cached_input_tokens.is_some()
            || receipt.uncached_input_tokens.is_some()
            || receipt.cache_creation_input_tokens.is_some()
            || receipt.output_tokens.is_some();
        if !has_any_tokens {
            return None;
        }
        let entry = self.lookup(model_id)?;
        let billed = EffectiveBilledTokens::from_receipt(receipt);
        entry.compute_cost_usd(billed)
    }

    /// Converts this catalog into a [`ModelCachePricing`] map compatible with `ReconcileConfig`.
    #[must_use]
    pub fn to_cache_pricing_table(&self) -> BTreeMap<String, ModelCachePricing> {
        self.entries
            .iter()
            .map(|(model_id, entry)| {
                (
                    model_id.clone(),
                    ModelCachePricing {
                        input_price_per_million_usd: entry.input_per_1m,
                        cached_input_price_per_million_usd: entry.cached_input_per_1m,
                        cache_creation_price_per_million_usd: entry.cache_write_per_1m,
                    },
                )
            })
            .collect()
    }
}

/// Converts a finite, non-negative USD value to micro-USD (`1 USD = 1_000_000 micros`),
/// rounding to the nearest micro.
#[must_use]
pub fn usd_to_micros(usd: f64) -> Option<u64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let scaled = (usd * 1_000_000.0).round();
    if !scaled.is_finite() || scaled > u64::MAX as f64 {
        return None;
    }
    Some(scaled as u64)
}

/// Converts a finite, non-negative USD value to micro-USD, rounding upward to the next micro.
#[must_use]
pub fn usd_to_micros_ceil(usd: f64) -> Option<u64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let scaled = (usd * 1_000_000.0).ceil();
    if !scaled.is_finite() || scaled > u64::MAX as f64 {
        return None;
    }
    Some(scaled as u64)
}

fn normalize_model_key(raw: &str) -> Result<String, PricingError> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(PricingError::EmptyModelId);
    }
    Ok(normalized)
}

fn strip_model_namespace(model: &str) -> &str {
    if let Some(rest) = model.strip_prefix("models/") {
        return rest;
    }
    if let Some((_, rest)) = model.split_once('/')
        && !rest.is_empty()
    {
        return rest;
    }
    model
}

fn is_snapshot_suffix(suffix: &str) -> bool {
    let Some(tail) = suffix.strip_prefix('-') else {
        return false;
    };
    if tail.is_empty() {
        return false;
    }
    let is_numeric_tag = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            && s.split('-').all(|part| !part.is_empty())
    };
    if is_numeric_tag(tail) {
        return true;
    }
    for prefix in ["latest", "preview", "exp"] {
        if tail == prefix {
            return true;
        }
        if let Some(rest) = tail.strip_prefix(prefix).and_then(|s| s.strip_prefix('-'))
            && is_numeric_tag(rest)
        {
            return true;
        }
    }
    false
}

pub(crate) fn is_spoofed_raw_source(raw_source: Option<&str>) -> bool {
    raw_source.is_some_and(|source| {
        let lower = source.to_ascii_lowercase();
        ["mock", "simulated", "estimated"]
            .into_iter()
            .any(|tag| lower.contains(tag))
    })
}
