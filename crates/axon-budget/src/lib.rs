#![forbid(unsafe_code)]

use axon_protocol::{ProviderUsageReceipt, UsageProvenance};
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

#[cfg(test)]
mod tests;
