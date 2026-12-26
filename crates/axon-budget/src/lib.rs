#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use axon_protocol::{
    ContextWindowBudget, ContextWindowSemantics, PrefixCalibrationIdentity, PrefixUsageCalibration,
    ProviderUsageReceipt, UsageProvenance,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod pricing;
mod reconcile;

pub use pricing::*;
pub use reconcile::*;

/// Default maximum number of per-call usage records retained in [`BudgetLedger`].
pub const DEFAULT_MAX_CALL_HISTORY: usize = 500;

/// Purpose category for a single model API call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallUsagePurpose {
    Turn,
    ToolRound,
    CompactionSummary,
    Subagent,
}

/// Per-call token usage, latency, provenance, and optional estimated cost record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallUsageRecord {
    pub call_id: String,
    pub session_id: String,
    pub turn_index: u64,
    pub round_index: u64,
    pub purpose: CallUsagePurpose,
    pub provider_id: String,
    pub model_id: String,
    pub api_format: String,
    pub input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub latency_ms: u64,
    pub provenance: UsageProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    pub timestamp_ms: u64,
}

/// Aggregated usage summary for a single model identifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageSummary {
    pub model_id: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    pub real_billed_calls: u64,
    pub simulated_calls: u64,
}

/// Aggregated usage summary for a single [`CallUsagePurpose`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PurposeUsageSummary {
    pub purpose: CallUsagePurpose,
    pub calls: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

/// Aggregated breakdown of recorded per-call usage history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageBreakdown {
    pub total_calls: u64,
    pub real_billed_calls: u64,
    pub simulated_calls: u64,
    pub estimated_calls: u64,
    pub total_input_tokens: u64,
    pub total_cached_input_tokens: u64,
    pub total_cache_creation_tokens: u64,
    pub total_output_tokens: u64,
    pub total_reasoning_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall_cache_hit_rate_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real_cache_hit_rate_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_estimated_cost_usd: Option<f64>,
    pub by_model: Vec<ModelUsageSummary>,
    pub by_purpose: Vec<PurposeUsageSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetLimits {
    pub soft_token_limit: Option<u64>,
    pub hard_token_limit: Option<u64>,
    pub soft_cost_micros_limit: Option<u64>,
    pub hard_cost_micros_limit: Option<u64>,
}

impl BudgetLimits {
    pub fn validate(&self) -> Result<(), BudgetError> {
        if self
            .soft_token_limit
            .zip(self.hard_token_limit)
            .is_some_and(|(s, h)| s > h)
        {
            return Err(BudgetError::InvalidLimits(
                "soft token limit exceeds hard token limit",
            ));
        }
        if self
            .soft_cost_micros_limit
            .zip(self.hard_cost_micros_limit)
            .is_some_and(|(s, h)| s > h)
        {
            return Err(BudgetError::InvalidLimits(
                "soft cost limit exceeds hard cost limit",
            ));
        }
        Ok(())
    }

    /// Returns a copy of these limits with `hard_cost_micros_limit` set from a USD amount.
    pub fn with_hard_cost_usd_limit(mut self, limit_usd: f64) -> Result<Self, BudgetError> {
        let micros = usd_to_micros(limit_usd).ok_or(BudgetError::InvalidLimits(
            "hard cost USD limit must be finite and non-negative",
        ))?;
        self.hard_cost_micros_limit = Some(micros);
        self.validate()?;
        Ok(self)
    }

    /// Returns a copy of these limits with `soft_cost_micros_limit` set from a USD amount.
    pub fn with_soft_cost_usd_limit(mut self, limit_usd: f64) -> Result<Self, BudgetError> {
        let micros = usd_to_micros(limit_usd).ok_or(BudgetError::InvalidLimits(
            "soft cost USD limit must be finite and non-negative",
        ))?;
        self.soft_cost_micros_limit = Some(micros);
        self.validate()?;
        Ok(self)
    }

    /// Returns the configured hard cost limit converted to USD, if any.
    #[must_use]
    pub fn hard_cost_usd_limit(&self) -> Option<f64> {
        self.hard_cost_micros_limit
            .map(|micros| micros as f64 / 1_000_000.0)
    }
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum BudgetError {
    #[error("invalid budget limits: {0}")]
    InvalidLimits(&'static str),
    #[error("arithmetic overflow in {field}")]
    ArithmeticOverflow { field: &'static str },
    #[error("inconsistent receipt tokens: {detail}")]
    InconsistentReceiptTokens { detail: String },
    #[error("rejected provenance {provenance:?}: {reason}")]
    ProvenanceSpoofingRejected {
        provenance: UsageProvenance,
        reason: String,
    },
    #[error("attempted {attempted_total} tokens exceeds hard limit {hard_limit}")]
    HardTokenLimitExceeded {
        attempted_total: u64,
        hard_limit: u64,
    },
    #[error(
        "attempted cost {attempted_total_micros} micros exceeds hard limit {hard_limit_micros}"
    )]
    HardCostLimitExceeded {
        attempted_total_micros: u64,
        hard_limit_micros: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BudgetAlert {
    SoftTokenLimitReached {
        current: u64,
        soft_limit: u64,
    },
    SoftCostLimitReached {
        current_micros: u64,
        soft_limit_micros: u64,
    },
    PendingReconciliation {
        provenance: UsageProvenance,
        missing_tokens: bool,
        missing_cost: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceBucket {
    pub receipt_count: u64,
    pub unreconciled_receipt_count: u64,
    pub total_input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub uncached_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cost_micros: Option<u64>,
}

fn add(a: u64, b: u64, field: &'static str) -> Result<u64, BudgetError> {
    a.checked_add(b)
        .ok_or(BudgetError::ArithmeticOverflow { field })
}

fn accumulate(
    sum: &mut Option<u64>,
    value: Option<u64>,
    field: &'static str,
) -> Result<(), BudgetError> {
    if let Some(value) = value {
        *sum = Some(match *sum {
            Some(previous) => add(previous, value, field)?,
            None => value,
        });
    }
    Ok(())
}

fn receipt_tokens(receipt: &ProviderUsageReceipt) -> Result<Option<u64>, BudgetError> {
    let components = [
        receipt.cached_input_tokens,
        receipt.uncached_input_tokens,
        receipt.cache_creation_input_tokens,
    ];
    let known = components
        .into_iter()
        .flatten()
        .try_fold(0, |sum, n| add(sum, n, "input_token_components"))?;
    let Some(input) = receipt.total_input_tokens else {
        return Ok(None);
    };
    if known > input {
        return Err(BudgetError::InconsistentReceiptTokens {
            detail: format!("known input components sum to {known}, exceeding total input {input}"),
        });
    }
    receipt
        .output_tokens
        .map(|output| add(input, output, "total_tokens"))
        .transpose()
}

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetLedger {
    limits: BudgetLimits,
    real: ProvenanceBucket,
    simulated: ProvenanceBucket,
    estimated: ProvenanceBucket,
    call_history: Vec<CallUsageRecord>,
    max_call_history: usize,
    cumulative_real_cost_usd: f64,
    hard_cost_usd_limit: Option<f64>,
}

impl BudgetLedger {
    pub fn new(limits: BudgetLimits) -> Result<Self, BudgetError> {
        limits.validate()?;
        Ok(Self {
            limits,
            real: ProvenanceBucket::default(),
            simulated: ProvenanceBucket::default(),
            estimated: ProvenanceBucket::default(),
            call_history: Vec::new(),
            max_call_history: DEFAULT_MAX_CALL_HISTORY,
            cumulative_real_cost_usd: 0.0,
            hard_cost_usd_limit: None,
        })
    }

    /// Configures an explicit hard cost circuit-breaker limit in USD for priced real calls.
    pub fn with_hard_cost_usd_limit(mut self, limit_usd: f64) -> Result<Self, BudgetError> {
        self.set_hard_cost_usd_limit(Some(limit_usd))?;
        Ok(self)
    }

    /// Updates or clears the explicit hard cost circuit-breaker limit in USD.
    pub fn set_hard_cost_usd_limit(&mut self, limit_usd: Option<f64>) -> Result<(), BudgetError> {
        if let Some(limit) = limit_usd
            && (!limit.is_finite() || limit < 0.0)
        {
            return Err(BudgetError::InvalidLimits(
                "hard cost USD limit must be finite and non-negative",
            ));
        }
        self.hard_cost_usd_limit = limit_usd;
        Ok(())
    }

    /// Returns the active hard cost limit in USD, preferring any explicit USD override over
    /// `limits.hard_cost_micros_limit`.
    #[must_use]
    pub fn hard_cost_usd_limit(&self) -> Option<f64> {
        self.hard_cost_usd_limit
            .or_else(|| self.limits.hard_cost_usd_limit())
    }

    /// Returns cumulative USD cost accrued from priced `RealProviderReceipt` calls.
    ///
    /// Persists even after older entries are evicted from the bounded `call_history` FIFO.
    #[must_use]
    pub fn cumulative_real_cost_usd(&self) -> f64 {
        self.cumulative_real_cost_usd
    }

    /// Returns `true` when cumulative real cost has reached or exceeded the active hard USD limit.
    #[must_use]
    pub fn is_hard_cost_limit_reached(&self) -> bool {
        self.hard_cost_usd_limit().is_some_and(|limit| {
            if limit == 0.0 {
                self.cumulative_real_cost_usd > 0.0
            } else {
                self.cumulative_real_cost_usd >= limit - 1e-12
            }
        })
    }

    /// Computes honest call pricing from `catalog`, enforces any hard USD limit atomically
    /// for real provider receipts, updates cumulative real cost, and appends the record to
    /// `call_history`.
    ///
    /// Provenance iron law: non-real records (`SimulatedMockServer`, `EstimatedUnavailable`)
    /// always have `estimated_cost_usd` forced to `None` and never trip cost circuit breakers.
    pub fn record_call_usage_priced(
        &mut self,
        mut rec: CallUsageRecord,
        catalog: &ModelPricingCatalog,
    ) -> Result<PricedCallOutcome, BudgetError> {
        let effective_tokens = EffectiveBilledTokens::from_call_record(&rec);
        let computed_cost_usd = catalog.estimate_call_cost_usd(&rec);
        let active_limit = self.hard_cost_usd_limit();

        if rec.provenance == UsageProvenance::RealProviderReceipt {
            rec.estimated_cost_usd = computed_cost_usd;
            if let (Some(cost), Some(limit_usd)) = (computed_cost_usd, active_limit) {
                let attempted = self.cumulative_real_cost_usd + cost;
                if attempted > limit_usd + 1e-12 {
                    let hard_limit_micros = usd_to_micros(limit_usd).unwrap_or(u64::MAX);
                    let attempted_total_micros = usd_to_micros_ceil(attempted)
                        .unwrap_or(u64::MAX)
                        .max(hard_limit_micros.saturating_add(1));
                    return Err(BudgetError::HardCostLimitExceeded {
                        attempted_total_micros,
                        hard_limit_micros,
                    });
                }
            }
            if let Some(cost) = computed_cost_usd {
                self.cumulative_real_cost_usd += cost;
            }
        } else {
            rec.estimated_cost_usd = None;
        }

        self.record_call_usage(rec);

        Ok(PricedCallOutcome {
            effective_tokens,
            computed_cost_usd,
            cumulative_real_cost_usd: self.cumulative_real_cost_usd,
            hard_cost_limit_tripped: self.is_hard_cost_limit_reached(),
            hard_cost_usd_limit: active_limit,
        })
    }

    /// Appends a per-call usage record, evicting the oldest entries if the FIFO cap is exceeded.
    pub fn record_call_usage(&mut self, rec: CallUsageRecord) {
        self.call_history.push(rec);
        if self.call_history.len() > self.max_call_history {
            let excess = self.call_history.len() - self.max_call_history;
            self.call_history.drain(..excess);
        }
    }

    /// Returns the bounded FIFO history of recorded per-call usage entries.
    #[must_use]
    pub fn call_history(&self) -> &[CallUsageRecord] {
        &self.call_history
    }

    /// Reconciles recorded per-call usage against an external vendor billing export.
    #[must_use]
    pub fn reconcile_external_bill(
        &self,
        rows: &[ExternalBillRow],
        config: &ReconcileConfig,
    ) -> BillReconciliationReport {
        reconcile_call_usage(&self.call_history, rows, config)
    }

    /// Sets the maximum number of retained call history records (clamped to `>= 1`),
    /// immediately trimming the oldest entries if needed.
    pub fn set_max_call_history(&mut self, max: usize) {
        let clamped = max.max(1);
        self.max_call_history = clamped;
        if self.call_history.len() > clamped {
            let excess = self.call_history.len() - clamped;
            self.call_history.drain(..excess);
        }
    }

    /// Computes a deterministic breakdown of recorded per-call usage by model, purpose,
    /// provenance, and cache hit rate.
    #[must_use]
    pub fn usage_breakdown(&self) -> UsageBreakdown {
        let mut total_calls: u64 = 0;
        let mut real_billed_calls: u64 = 0;
        let mut simulated_calls: u64 = 0;
        let mut estimated_calls: u64 = 0;
        let mut total_input_tokens: u64 = 0;
        let mut total_cached_input_tokens: u64 = 0;
        let mut total_cache_creation_tokens: u64 = 0;
        let mut total_output_tokens: u64 = 0;
        let mut total_reasoning_tokens: u64 = 0;
        let mut real_input_tokens: u64 = 0;
        let mut real_cached_input_tokens: u64 = 0;
        let mut total_estimated_cost_usd: Option<f64> = None;

        let mut by_model_map: BTreeMap<String, ModelUsageSummary> = BTreeMap::new();
        let mut by_purpose_map: BTreeMap<CallUsagePurpose, PurposeUsageSummary> = BTreeMap::new();

        for rec in &self.call_history {
            let input = rec.input_tokens.unwrap_or(0);
            let cached = rec.cached_input_tokens.unwrap_or(0);
            let cache_creation = rec.cache_creation_tokens.unwrap_or(0);
            let output = rec.output_tokens.unwrap_or(0);
            let reasoning = rec.reasoning_tokens.unwrap_or(0);

            total_calls = total_calls.saturating_add(1);
            total_input_tokens = total_input_tokens.saturating_add(input);
            total_cached_input_tokens = total_cached_input_tokens.saturating_add(cached);
            total_cache_creation_tokens =
                total_cache_creation_tokens.saturating_add(cache_creation);
            total_output_tokens = total_output_tokens.saturating_add(output);
            total_reasoning_tokens = total_reasoning_tokens.saturating_add(reasoning);

            if let Some(cost) = rec.estimated_cost_usd {
                total_estimated_cost_usd =
                    Some(total_estimated_cost_usd.map_or(cost, |prev| prev + cost));
            }

            let (is_real, is_simulated) = match rec.provenance {
                UsageProvenance::RealProviderReceipt => {
                    real_billed_calls = real_billed_calls.saturating_add(1);
                    real_input_tokens = real_input_tokens.saturating_add(input);
                    real_cached_input_tokens = real_cached_input_tokens.saturating_add(cached);
                    (true, false)
                }
                UsageProvenance::SimulatedMockServer => {
                    simulated_calls = simulated_calls.saturating_add(1);
                    (false, true)
                }
                UsageProvenance::EstimatedUnavailable => {
                    estimated_calls = estimated_calls.saturating_add(1);
                    (false, false)
                }
            };

            let model_entry =
                by_model_map
                    .entry(rec.model_id.clone())
                    .or_insert_with(|| ModelUsageSummary {
                        model_id: rec.model_id.clone(),
                        calls: 0,
                        input_tokens: 0,
                        cached_input_tokens: 0,
                        output_tokens: 0,
                        reasoning_tokens: 0,
                        estimated_cost_usd: None,
                        real_billed_calls: 0,
                        simulated_calls: 0,
                    });
            model_entry.calls = model_entry.calls.saturating_add(1);
            model_entry.input_tokens = model_entry.input_tokens.saturating_add(input);
            model_entry.cached_input_tokens =
                model_entry.cached_input_tokens.saturating_add(cached);
            model_entry.output_tokens = model_entry.output_tokens.saturating_add(output);
            model_entry.reasoning_tokens = model_entry.reasoning_tokens.saturating_add(reasoning);
            if let Some(cost) = rec.estimated_cost_usd {
                model_entry.estimated_cost_usd = Some(
                    model_entry
                        .estimated_cost_usd
                        .map_or(cost, |prev| prev + cost),
                );
            }
            if is_real {
                model_entry.real_billed_calls = model_entry.real_billed_calls.saturating_add(1);
            } else if is_simulated {
                model_entry.simulated_calls = model_entry.simulated_calls.saturating_add(1);
            }

            let purpose_entry =
                by_purpose_map
                    .entry(rec.purpose)
                    .or_insert_with(|| PurposeUsageSummary {
                        purpose: rec.purpose,
                        calls: 0,
                        input_tokens: 0,
                        cached_input_tokens: 0,
                        output_tokens: 0,
                        reasoning_tokens: 0,
                        estimated_cost_usd: None,
                    });
            purpose_entry.calls = purpose_entry.calls.saturating_add(1);
            purpose_entry.input_tokens = purpose_entry.input_tokens.saturating_add(input);
            purpose_entry.cached_input_tokens =
                purpose_entry.cached_input_tokens.saturating_add(cached);
            purpose_entry.output_tokens = purpose_entry.output_tokens.saturating_add(output);
            purpose_entry.reasoning_tokens =
                purpose_entry.reasoning_tokens.saturating_add(reasoning);
            if let Some(cost) = rec.estimated_cost_usd {
                purpose_entry.estimated_cost_usd = Some(
                    purpose_entry
                        .estimated_cost_usd
                        .map_or(cost, |prev| prev + cost),
                );
            }
        }

        let overall_cache_hit_rate_pct = if total_input_tokens == 0 {
            None
        } else {
            Some((total_cached_input_tokens as f64 / total_input_tokens as f64) * 100.0)
        };
        let real_cache_hit_rate_pct = if real_input_tokens == 0 {
            None
        } else {
            Some((real_cached_input_tokens as f64 / real_input_tokens as f64) * 100.0)
        };

        UsageBreakdown {
            total_calls,
            real_billed_calls,
            simulated_calls,
            estimated_calls,
            total_input_tokens,
            total_cached_input_tokens,
            total_cache_creation_tokens,
            total_output_tokens,
            total_reasoning_tokens,
            overall_cache_hit_rate_pct,
            real_cache_hit_rate_pct,
            total_estimated_cost_usd,
            by_model: by_model_map.into_values().collect(),
            by_purpose: by_purpose_map.into_values().collect(),
        }
    }

    pub fn limits(&self) -> &BudgetLimits {
        &self.limits
    }

    pub fn bucket(&self, provenance: UsageProvenance) -> &ProvenanceBucket {
        match provenance {
            UsageProvenance::RealProviderReceipt => &self.real,
            UsageProvenance::SimulatedMockServer => &self.simulated,
            UsageProvenance::EstimatedUnavailable => &self.estimated,
        }
    }

    pub fn real_billed(&self) -> &ProvenanceBucket {
        &self.real
    }

    pub fn has_unreconciled_real_receipts(&self) -> bool {
        self.real.unreconciled_receipt_count > 0
    }

    pub fn record_real_billing_receipt(
        &mut self,
        receipt: &ProviderUsageReceipt,
        cost_micros: Option<u64>,
    ) -> Result<Vec<BudgetAlert>, BudgetError> {
        if receipt.provenance != UsageProvenance::RealProviderReceipt {
            return Err(BudgetError::ProvenanceSpoofingRejected {
                provenance: receipt.provenance,
                reason: "real billing requires a real provider receipt".into(),
            });
        }
        self.record_receipt(receipt, cost_micros)
    }

    pub fn record_receipt(
        &mut self,
        receipt: &ProviderUsageReceipt,
        cost_micros: Option<u64>,
    ) -> Result<Vec<BudgetAlert>, BudgetError> {
        let real = receipt.provenance == UsageProvenance::RealProviderReceipt;
        if real
            && receipt.raw_source.as_deref().is_some_and(|source| {
                let source = source.to_ascii_lowercase();
                ["mock", "simulated", "estimated"]
                    .into_iter()
                    .any(|tag| source.contains(tag))
            })
        {
            return Err(BudgetError::ProvenanceSpoofingRejected {
                provenance: receipt.provenance,
                reason: "raw_source indicates mock, simulated, or estimated usage".into(),
            });
        }
        let tokens = receipt_tokens(receipt)?;
        let bucket = match receipt.provenance {
            UsageProvenance::RealProviderReceipt => &mut self.real,
            UsageProvenance::SimulatedMockServer => &mut self.simulated,
            UsageProvenance::EstimatedUnavailable => &mut self.estimated,
        };
        // Stage all changes so an overflow or hard limit leaves the ledger untouched.
        let mut next = bucket.clone();
        next.receipt_count = add(next.receipt_count, 1, "receipt_count")?;
        accumulate(
            &mut next.total_input_tokens,
            receipt.total_input_tokens,
            "total_input_tokens",
        )?;
        accumulate(
            &mut next.cached_input_tokens,
            receipt.cached_input_tokens,
            "cached_input_tokens",
        )?;
        accumulate(
            &mut next.uncached_input_tokens,
            receipt.uncached_input_tokens,
            "uncached_input_tokens",
        )?;
        accumulate(
            &mut next.cache_creation_input_tokens,
            receipt.cache_creation_input_tokens,
            "cache_creation_input_tokens",
        )?;
        accumulate(
            &mut next.output_tokens,
            receipt.output_tokens,
            "output_tokens",
        )?;
        accumulate(&mut next.total_tokens, tokens, "total_tokens")?;
        accumulate(&mut next.cost_micros, cost_micros, "cost_micros")?;

        let mut alerts = Vec::new();
        if tokens.is_none() || cost_micros.is_none() {
            next.unreconciled_receipt_count = add(
                next.unreconciled_receipt_count,
                1,
                "unreconciled_receipt_count",
            )?;
            alerts.push(BudgetAlert::PendingReconciliation {
                provenance: receipt.provenance,
                missing_tokens: tokens.is_none(),
                missing_cost: cost_micros.is_none(),
            });
        }
        if real {
            let limits = &self.limits;
            if let Some((attempted_total, hard_limit)) =
                next.total_tokens.zip(limits.hard_token_limit)
                && attempted_total > hard_limit
            {
                return Err(BudgetError::HardTokenLimitExceeded {
                    attempted_total,
                    hard_limit,
                });
            }
            if let Some((attempted_total_micros, hard_limit_micros)) =
                next.cost_micros.zip(limits.hard_cost_micros_limit)
                && attempted_total_micros > hard_limit_micros
            {
                return Err(BudgetError::HardCostLimitExceeded {
                    attempted_total_micros,
                    hard_limit_micros,
                });
            }
            if let Some((current, soft_limit)) = next.total_tokens.zip(limits.soft_token_limit)
                && current >= soft_limit
            {
                alerts.push(BudgetAlert::SoftTokenLimitReached {
                    current,
                    soft_limit,
                });
            }
            if let Some((current_micros, soft_limit_micros)) =
                next.cost_micros.zip(limits.soft_cost_micros_limit)
                && current_micros >= soft_limit_micros
            {
                alerts.push(BudgetAlert::SoftCostLimitReached {
                    current_micros,
                    soft_limit_micros,
                });
            }
        }
        *bucket = next;
        Ok(alerts)
    }
}

/// Reason a cached prefix token calibration was invalidated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationInvalidationReason {
    Compaction,
    ToolsChanged,
    ModelSwitched,
    MediaChanged,
    Manual,
}

/// Origin of a prompt token estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenEstimateSource {
    CalibratedPrefixPlusSuffix,
    HeuristicFallback,
}

/// Prompt token estimate split into a calibrated prefix and a heuristic suffix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibratedTokenEstimate {
    pub total_tokens: u64,
    pub prefix_tokens: u64,
    pub suffix_tokens: u64,
    pub source: TokenEstimateSource,
}

/// Preflight budget decision derived from a single [`CalibratedTokenEstimate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightBudgetDecision {
    pub effective_window_tokens: u64,
    pub estimated_tokens: u64,
    pub exceeds_hard_cap: bool,
    pub needs_compaction: bool,
}

/// Computes a prompt token estimate from an optional prefix calibration.
///
/// When the calibration matches `current_identity`, the calibrated prefix (settled
/// input tokens plus headroom) is combined with `suffix_heuristic_tokens`. The
/// calibrated total is never inflated with `full_heuristic_tokens.max(...)`.
#[must_use]
pub fn compute_calibrated_token_estimate(
    calibration: Option<&PrefixUsageCalibration>,
    current_identity: &PrefixCalibrationIdentity,
    suffix_heuristic_tokens: u64,
    full_heuristic_tokens: u64,
) -> CalibratedTokenEstimate {
    if let Some(cal) = calibration
        && cal.matches(current_identity)
    {
        let prefix_tokens = cal.calibrated_prefix_tokens();
        let total_tokens = prefix_tokens.saturating_add(suffix_heuristic_tokens);
        return CalibratedTokenEstimate {
            total_tokens,
            prefix_tokens,
            suffix_tokens: suffix_heuristic_tokens,
            source: TokenEstimateSource::CalibratedPrefixPlusSuffix,
        };
    }
    CalibratedTokenEstimate {
        total_tokens: full_heuristic_tokens,
        prefix_tokens: 0,
        suffix_tokens: full_heuristic_tokens,
        source: TokenEstimateSource::HeuristicFallback,
    }
}

/// Tracks a single settled prefix calibration bound to a generation and identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrefixUsageCalibrator {
    window: ContextWindowBudget,
    active_calibration: Option<PrefixUsageCalibration>,
    generation: u64,
    last_invalidation: Option<CalibrationInvalidationReason>,
}

impl PrefixUsageCalibrator {
    #[must_use]
    pub fn new(window: ContextWindowBudget) -> Self {
        Self {
            window,
            active_calibration: None,
            generation: 0,
            last_invalidation: None,
        }
    }

    #[must_use]
    pub fn window(&self) -> &ContextWindowBudget {
        &self.window
    }

    pub fn window_mut(&mut self) -> &mut ContextWindowBudget {
        &mut self.window
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn active_calibration(&self) -> Option<&PrefixUsageCalibration> {
        self.active_calibration.as_ref()
    }

    #[must_use]
    pub fn last_invalidation(&self) -> Option<CalibrationInvalidationReason> {
        self.last_invalidation
    }

    pub fn set_user_context_window(&mut self, cap: Option<u64>) {
        self.window.set_user_context_window(cap);
    }

    pub fn set_reported_context_window(&mut self, reported: Option<u64>) {
        self.window.set_reported_context_window(reported);
    }

    pub fn set_window_semantics(&mut self, semantics: ContextWindowSemantics) {
        self.window.semantics = semantics;
    }

    /// Records settled provider input usage for `identity` as the active calibration.
    ///
    /// Returns `false` without storing when the receipt is estimated/unavailable, when no
    /// settled input token count can be derived, or when `identity.generation` is stale.
    pub fn record_settled_input_usage(
        &mut self,
        identity: PrefixCalibrationIdentity,
        receipt: &ProviderUsageReceipt,
    ) -> bool {
        if receipt.provenance == UsageProvenance::EstimatedUnavailable {
            return false;
        }
        let settled = match receipt.total_input_tokens {
            Some(total) => total,
            None => {
                let components = [
                    receipt.cached_input_tokens,
                    receipt.uncached_input_tokens,
                    receipt.cache_creation_input_tokens,
                ];
                if components.iter().all(Option::is_none) {
                    return false;
                }
                let mut sum = 0u64;
                for component in components.into_iter().flatten() {
                    let Some(next) = sum.checked_add(component) else {
                        return false;
                    };
                    sum = next;
                }
                sum
            }
        };
        if identity.generation != self.generation {
            return false;
        }
        self.active_calibration = Some(PrefixUsageCalibration::new(identity, settled));
        true
    }

    /// Immediately clears the active calibration and bumps the generation counter.
    pub fn invalidate(&mut self, reason: CalibrationInvalidationReason) {
        self.active_calibration = None;
        self.generation = self.generation.saturating_add(1);
        self.last_invalidation = Some(reason);
    }

    #[must_use]
    pub fn compute_calibrated_token_estimate(
        calibration: Option<&PrefixUsageCalibration>,
        current_identity: &PrefixCalibrationIdentity,
        suffix_heuristic_tokens: u64,
        full_heuristic_tokens: u64,
    ) -> CalibratedTokenEstimate {
        compute_calibrated_token_estimate(
            calibration,
            current_identity,
            suffix_heuristic_tokens,
            full_heuristic_tokens,
        )
    }

    #[must_use]
    pub fn estimate_prompt_tokens(
        &self,
        current_identity: &PrefixCalibrationIdentity,
        suffix_heuristic_tokens: u64,
        full_heuristic_tokens: u64,
    ) -> CalibratedTokenEstimate {
        compute_calibrated_token_estimate(
            self.active_calibration.as_ref(),
            current_identity,
            suffix_heuristic_tokens,
            full_heuristic_tokens,
        )
    }

    #[must_use]
    pub fn evaluate_preflight(
        &self,
        estimate: &CalibratedTokenEstimate,
        trigger_tokens: u64,
        hard_cap_ratio_pct: u8,
        shared_peer_tokens: u64,
    ) -> PreflightBudgetDecision {
        let effective_window_tokens = self.window.effective_budget_for_usage(shared_peer_tokens);
        let hard_cap_tokens =
            effective_window_tokens.saturating_mul(u64::from(hard_cap_ratio_pct.min(100))) / 100;
        let estimated_tokens = estimate.total_tokens;
        PreflightBudgetDecision {
            effective_window_tokens,
            estimated_tokens,
            exceeds_hard_cap: estimated_tokens >= hard_cap_tokens,
            needs_compaction: estimated_tokens > trigger_tokens,
        }
    }
}

#[cfg(test)]
mod tests;
