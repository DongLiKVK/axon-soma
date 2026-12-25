use super::*;
use UsageProvenance::{EstimatedUnavailable, RealProviderReceipt, SimulatedMockServer};
use axon_protocol::{ProviderUsageReceipt, UsageProvenance};

fn receipt(provenance: UsageProvenance) -> ProviderUsageReceipt {
    ProviderUsageReceipt {
        total_input_tokens: Some(6),
        cached_input_tokens: Some(2),
        uncached_input_tokens: Some(3),
        cache_creation_input_tokens: Some(1),
        output_tokens: Some(4),
        provenance,
        raw_source: None,
    }
}

fn unlimited() -> BudgetLedger {
    BudgetLedger::new(BudgetLimits::default()).unwrap()
}

fn snapshot(bucket: &ProvenanceBucket) -> (u64, u64, [Option<u64>; 7]) {
    (
        bucket.receipt_count,
        bucket.unreconciled_receipt_count,
        [
            bucket.total_input_tokens,
            bucket.cached_input_tokens,
            bucket.uncached_input_tokens,
            bucket.cache_creation_input_tokens,
            bucket.output_tokens,
            bucket.total_tokens,
            bucket.cost_micros,
        ],
    )
}

#[test]
fn invalid_limits_rejected() {
    for limits in [
        BudgetLimits {
            soft_token_limit: Some(11),
            hard_token_limit: Some(10),
            ..BudgetLimits::default()
        },
        BudgetLimits {
            soft_cost_micros_limit: Some(11),
            hard_cost_micros_limit: Some(10),
            ..BudgetLimits::default()
        },
    ] {
        assert!(matches!(
            limits.validate(),
            Err(BudgetError::InvalidLimits(_))
        ));
        assert!(matches!(
            BudgetLedger::new(limits),
            Err(BudgetError::InvalidLimits(_))
        ));
    }
}

#[test]
fn strict_provenance_bucket_isolation() {
    let mut ledger = BudgetLedger::new(BudgetLimits {
        hard_token_limit: Some(1),
        hard_cost_micros_limit: Some(1),
        ..BudgetLimits::default()
    })
    .unwrap();
    let real = snapshot(ledger.real_billed());
    for (source, other, cost) in [
        (SimulatedMockServer, EstimatedUnavailable, 20),
        (EstimatedUnavailable, SimulatedMockServer, 30),
    ] {
        let untouched = snapshot(ledger.bucket(other));
        ledger.record_receipt(&receipt(source), Some(cost)).unwrap();
        let bucket = ledger.bucket(source);
        assert_eq!(bucket.receipt_count, 1);
        assert_eq!(bucket.total_tokens, Some(10));
        assert_eq!(bucket.cost_micros, Some(cost));
        assert_eq!(snapshot(ledger.bucket(other)), untouched);
        assert_eq!(snapshot(ledger.real_billed()), real);
    }
}

#[test]
fn real_billing_rejects_non_real_provenance_and_spoofed_raw_source() {
    let mut ledger = unlimited();
    let before = snapshot(ledger.real_billed());
    for source in [SimulatedMockServer, EstimatedUnavailable] {
        assert!(matches!(
            ledger.record_real_billing_receipt(&receipt(source), Some(5)),
            Err(BudgetError::ProvenanceSpoofingRejected { .. })
        ));
        assert_eq!(snapshot(ledger.real_billed()), before);
    }
    for marker in ["mock", "Simulated", "ESTIMATED"] {
        let mut usage = receipt(RealProviderReceipt);
        usage.raw_source = Some(format!("provider/{marker}/usage"));
        assert!(matches!(
            ledger.record_real_billing_receipt(&usage, Some(5)),
            Err(BudgetError::ProvenanceSpoofingRejected { .. })
        ));
        assert_eq!(snapshot(ledger.real_billed()), before);
        assert!(matches!(
            ledger.record_receipt(&usage, Some(5)),
            Err(BudgetError::ProvenanceSpoofingRejected { .. })
        ));
        assert_eq!(snapshot(ledger.real_billed()), before);
    }
}

#[test]
fn missing_usage_and_cost_remain_none_and_mark_unreconciled() {
    let mut ledger = unlimited();
    let missing = ProviderUsageReceipt {
        total_input_tokens: None,
        cached_input_tokens: None,
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: None,
        provenance: RealProviderReceipt,
        raw_source: None,
    };
    let alerts = ledger.record_real_billing_receipt(&missing, None).unwrap();
    assert!(matches!(
        alerts.as_slice(),
        [BudgetAlert::PendingReconciliation {
            provenance: RealProviderReceipt,
            missing_tokens: true,
            missing_cost: true,
        }]
    ));
    assert_eq!(snapshot(ledger.real_billed()), (1, 1, [None; 7]));
    assert!(ledger.has_unreconciled_real_receipts());

    ledger
        .record_real_billing_receipt(&receipt(RealProviderReceipt), Some(7))
        .unwrap();
    assert_eq!(
        snapshot(ledger.real_billed()),
        (2, 1, [6, 2, 3, 1, 4, 10, 7].map(Some))
    );
    assert!(ledger.has_unreconciled_real_receipts());
}

#[test]
fn overflow_is_atomic_and_preserves_previous_bucket_state() {
    let mut ledger = unlimited();
    let usage = receipt(RealProviderReceipt);
    ledger.record_real_billing_receipt(&usage, Some(1)).unwrap();
    let state = |ledger: &BudgetLedger| {
        [
            RealProviderReceipt,
            SimulatedMockServer,
            EstimatedUnavailable,
        ]
        .map(|source| snapshot(ledger.bucket(source)))
    };
    let before = state(&ledger);
    let huge = ProviderUsageReceipt {
        total_input_tokens: Some(0),
        cached_input_tokens: Some(0),
        uncached_input_tokens: Some(0),
        cache_creation_input_tokens: Some(0),
        output_tokens: Some(u64::MAX),
        ..receipt(RealProviderReceipt)
    };
    for (entry, cost) in [(&huge, 1), (&usage, u64::MAX)] {
        assert!(matches!(
            ledger.record_real_billing_receipt(entry, Some(cost)),
            Err(BudgetError::ArithmeticOverflow { .. })
        ));
        assert_eq!(state(&ledger), before);
    }
}

#[test]
fn soft_and_hard_limits_enforced_atomically() {
    let mut ledger = BudgetLedger::new(BudgetLimits {
        soft_token_limit: Some(10),
        hard_token_limit: Some(20),
        soft_cost_micros_limit: Some(4),
        hard_cost_micros_limit: Some(10),
    })
    .unwrap();
    let usage = receipt(RealProviderReceipt);
    let alerts = ledger.record_real_billing_receipt(&usage, Some(5)).unwrap();
    assert!(alerts.iter().any(|alert| matches!(
        alert,
        BudgetAlert::SoftTokenLimitReached {
            current: 10,
            soft_limit: 10
        }
    )));
    assert!(alerts.iter().any(|alert| matches!(
        alert,
        BudgetAlert::SoftCostLimitReached {
            current_micros: 5,
            soft_limit_micros: 4
        }
    )));
    let before = snapshot(ledger.real_billed());
    assert!(matches!(
        ledger.record_real_billing_receipt(&usage, Some(6)),
        Err(BudgetError::HardCostLimitExceeded {
            attempted_total_micros: 11,
            hard_limit_micros: 10
        })
    ));
    assert_eq!(snapshot(ledger.real_billed()), before);
    let mut larger = usage;
    larger.output_tokens = Some(5);
    assert!(matches!(
        ledger.record_real_billing_receipt(&larger, Some(5)),
        Err(BudgetError::HardTokenLimitExceeded {
            attempted_total: 21,
            hard_limit: 20
        })
    ));
    assert_eq!(snapshot(ledger.real_billed()), before);
}

#[test]
fn inconsistent_token_components_rejected() {
    let mut ledger = unlimited();
    let before = snapshot(ledger.real_billed());
    let mut usage = receipt(RealProviderReceipt);
    usage.total_input_tokens = Some(5);
    assert!(matches!(
        ledger.record_real_billing_receipt(&usage, Some(5)),
        Err(BudgetError::InconsistentReceiptTokens { .. })
    ));
    assert_eq!(snapshot(ledger.real_billed()), before);
}
