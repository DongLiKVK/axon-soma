#![forbid(unsafe_code)]

use axon_protocol::{
    ContextWindowBudget, ContextWindowSemantics, PrefixCalibrationIdentity, PrefixUsageCalibration,
    ProviderUsageReceipt, UsageProvenance,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetLedger {
    limits: BudgetLimits,
    real: ProvenanceBucket,
    simulated: ProvenanceBucket,
    estimated: ProvenanceBucket,
}

impl BudgetLedger {
    pub fn new(limits: BudgetLimits) -> Result<Self, BudgetError> {
        limits.validate()?;
        Ok(Self {
            limits,
            real: ProvenanceBucket::default(),
            simulated: ProvenanceBucket::default(),
            estimated: ProvenanceBucket::default(),
        })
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
