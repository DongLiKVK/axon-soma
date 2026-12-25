use super::*;
use UsageProvenance::{EstimatedUnavailable, RealProviderReceipt, SimulatedMockServer};
use axon_protocol::{
    ContextWindowBudget, ContextWindowSemantics, PrefixCalibrationIdentity, ProviderUsageReceipt,
    UsageProvenance,
};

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

fn calibration_identity(generation: u64) -> PrefixCalibrationIdentity {
    PrefixCalibrationIdentity {
        generation,
        prefix_sha256: "prefix-a".to_string(),
        prefix_segment_count: 3,
        tools_sha256: "tools-a".to_string(),
        media_sha256: "media-a".to_string(),
        model_id: "gpt-5".to_string(),
        provider_id: "openai".to_string(),
    }
}

fn settled_receipt(input_tokens: Option<u64>, provenance: UsageProvenance) -> ProviderUsageReceipt {
    ProviderUsageReceipt {
        total_input_tokens: input_tokens,
        cached_input_tokens: None,
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: Some(1),
        provenance,
        raw_source: None,
    }
}

#[test]
fn calibrated_estimate_uses_ceil_headroom_without_raw_max_inflation() {
    let mut calibrator = PrefixUsageCalibrator::default();
    let identity = calibration_identity(0);
    assert!(calibrator.record_settled_input_usage(
        identity.clone(),
        &settled_receipt(Some(100), RealProviderReceipt)
    ));
    assert_eq!(
        calibrator
            .active_calibration()
            .expect("calibration stored")
            .calibrated_prefix_tokens(),
        110
    );
    // Full heuristic (1_000) is much larger than the calibrated total (130) and must not inflate it.
    let estimate = calibrator.estimate_prompt_tokens(&identity, 20, 1_000);
    assert_eq!(estimate.prefix_tokens, 110);
    assert_eq!(estimate.suffix_tokens, 20);
    assert_eq!(estimate.total_tokens, 130);
    assert_eq!(
        estimate.source,
        TokenEstimateSource::CalibratedPrefixPlusSuffix
    );

    // 10% of 101 is 10.1 -> ceil 11 headroom -> 112.
    assert!(calibrator.record_settled_input_usage(
        identity.clone(),
        &settled_receipt(Some(101), RealProviderReceipt)
    ));
    assert_eq!(
        calibrator
            .active_calibration()
            .expect("calibration stored")
            .calibrated_prefix_tokens(),
        112
    );
    assert_eq!(
        PrefixUsageCalibrator::compute_calibrated_token_estimate(
            calibrator.active_calibration(),
            &identity,
            8,
            5_000
        )
        .total_tokens,
        120
    );
}

#[test]
fn estimated_unavailable_and_empty_receipts_are_rejected() {
    let mut calibrator = PrefixUsageCalibrator::default();
    let identity = calibration_identity(0);
    assert!(!calibrator.record_settled_input_usage(
        identity.clone(),
        &settled_receipt(Some(100), EstimatedUnavailable)
    ));
    assert_eq!(calibrator.active_calibration(), None);
    assert_eq!(calibrator.generation(), 0);

    // No settled input signal at all is rejected as well.
    assert!(!calibrator.record_settled_input_usage(
        identity.clone(),
        &settled_receipt(None, RealProviderReceipt)
    ));
    assert_eq!(calibrator.active_calibration(), None);

    // Components are summed when the total input token count is absent.
    let mut components = settled_receipt(None, RealProviderReceipt);
    components.cached_input_tokens = Some(40);
    components.uncached_input_tokens = Some(50);
    components.cache_creation_input_tokens = Some(10);
    assert!(calibrator.record_settled_input_usage(identity, &components));
    assert_eq!(
        calibrator
            .active_calibration()
            .expect("calibration stored")
            .settled_input_tokens,
        100
    );
}

#[test]
fn stale_generation_receipts_are_rejected() {
    let mut calibrator = PrefixUsageCalibrator::default();
    let stale = calibration_identity(0);
    calibrator.invalidate(CalibrationInvalidationReason::Compaction);
    assert_eq!(calibrator.generation(), 1);
    assert!(
        !calibrator
            .record_settled_input_usage(stale, &settled_receipt(Some(100), RealProviderReceipt))
    );
    assert_eq!(calibrator.active_calibration(), None);

    let fresh = calibration_identity(1);
    assert!(
        calibrator
            .record_settled_input_usage(fresh, &settled_receipt(Some(100), RealProviderReceipt))
    );
    let stored = calibrator.active_calibration().expect("calibration stored");
    assert_eq!(stored.identity.generation, 1);
    assert_eq!(stored.settled_input_tokens, 100);
}

#[test]
fn invalidation_reasons_clear_calibration_and_bump_generation() {
    for reason in [
        CalibrationInvalidationReason::Compaction,
        CalibrationInvalidationReason::ToolsChanged,
        CalibrationInvalidationReason::ModelSwitched,
        CalibrationInvalidationReason::MediaChanged,
    ] {
        let mut calibrator = PrefixUsageCalibrator::default();
        let identity = calibration_identity(0);
        assert!(calibrator.record_settled_input_usage(
            identity.clone(),
            &settled_receipt(Some(250), RealProviderReceipt)
        ));
        assert!(calibrator.active_calibration().is_some());

        calibrator.invalidate(reason);
        assert_eq!(calibrator.active_calibration(), None, "{reason:?}");
        assert_eq!(calibrator.generation(), 1, "{reason:?}");
        assert_eq!(calibrator.last_invalidation(), Some(reason), "{reason:?}");

        let estimate = calibrator.estimate_prompt_tokens(&identity, 10, 400);
        assert_eq!(
            estimate.source,
            TokenEstimateSource::HeuristicFallback,
            "{reason:?}"
        );
        assert_eq!(estimate.total_tokens, 400, "{reason:?}");
        assert_eq!(estimate.prefix_tokens, 0, "{reason:?}");
        assert_eq!(estimate.suffix_tokens, 400, "{reason:?}");
    }
}

#[test]
fn identity_field_mismatches_fall_back_to_heuristic() {
    let mut calibrator = PrefixUsageCalibrator::default();
    let base = calibration_identity(0);
    assert!(calibrator.record_settled_input_usage(
        base.clone(),
        &settled_receipt(Some(100), RealProviderReceipt)
    ));
    type IdentityMutator = fn(&mut PrefixCalibrationIdentity);
    let mutations: [(&str, IdentityMutator); 4] = [
        ("tools_sha256", |id| {
            id.tools_sha256 = "tools-b".to_string();
        }),
        ("media_sha256", |id| {
            id.media_sha256 = "media-b".to_string();
        }),
        ("model_id", |id| {
            id.model_id = "gpt-5-mini".to_string();
        }),
        ("prefix_sha256", |id| {
            id.prefix_sha256 = "prefix-b".to_string();
        }),
    ];
    for (label, mutate) in mutations {
        let mut other = base.clone();
        mutate(&mut other);
        let estimate = calibrator.estimate_prompt_tokens(&other, 25, 900);
        assert_eq!(
            estimate.source,
            TokenEstimateSource::HeuristicFallback,
            "{label} mismatch must fall back"
        );
        assert_eq!(estimate.total_tokens, 900, "{label}");
        assert_eq!(estimate.prefix_tokens, 0, "{label}");
        assert_eq!(estimate.suffix_tokens, 900, "{label}");
    }

    let matched = calibrator.estimate_prompt_tokens(&base, 25, 900);
    assert_eq!(
        matched.source,
        TokenEstimateSource::CalibratedPrefixPlusSuffix
    );
    assert_eq!(matched.total_tokens, 135);
}

#[test]
fn context_window_caps_and_semantics_drive_preflight_window() {
    let mut calibrator = PrefixUsageCalibrator::new(ContextWindowBudget::new(90_000));
    assert_eq!(calibrator.window().effective_window_tokens(), 90_000);

    calibrator.set_reported_context_window(Some(200_000));
    assert_eq!(calibrator.window().effective_window_tokens(), 200_000);

    calibrator.set_user_context_window(Some(64_000));
    assert_eq!(calibrator.window().effective_window_tokens(), 64_000);

    calibrator.set_user_context_window(None);
    assert_eq!(calibrator.window().effective_window_tokens(), 200_000);

    calibrator.set_user_context_window(Some(0));
    assert_eq!(calibrator.window().effective_window_tokens(), 200_000);

    calibrator.set_user_context_window(Some(50_000));
    calibrator.set_reported_context_window(None);
    assert_eq!(calibrator.window().effective_window_tokens(), 50_000);

    calibrator.set_user_context_window(None);
    assert_eq!(calibrator.window().effective_window_tokens(), 90_000);

    let estimate = CalibratedTokenEstimate {
        total_tokens: 100,
        prefix_tokens: 0,
        suffix_tokens: 100,
        source: TokenEstimateSource::HeuristicFallback,
    };
    let mut calibrator = PrefixUsageCalibrator::new(ContextWindowBudget::new(90_000));
    let independent = calibrator.evaluate_preflight(&estimate, 80, 80, 50_000);
    assert_eq!(independent.effective_window_tokens, 90_000);

    calibrator.set_window_semantics(ContextWindowSemantics::Shared);
    let shared = calibrator.evaluate_preflight(&estimate, 80, 80, 50_000);
    assert_eq!(shared.effective_window_tokens, 40_000);

    calibrator.set_window_semantics(ContextWindowSemantics::Independent);
    calibrator.window_mut().reported_context_window_tokens = Some(120_000);
    let overridden = calibrator.evaluate_preflight(&estimate, 80, 80, 50_000);
    assert_eq!(overridden.effective_window_tokens, 120_000);
}

#[test]
fn compaction_trigger_and_hard_cap_share_calibrated_total() {
    let mut calibrator = PrefixUsageCalibrator::default();
    calibrator.set_reported_context_window(Some(250));
    let identity = calibration_identity(0);
    assert!(calibrator.record_settled_input_usage(
        identity.clone(),
        &settled_receipt(Some(100), RealProviderReceipt)
    ));

    // Calibrated total is 110 + 20 = 130, far below the 1_000 token full heuristic.
    let estimate = calibrator.estimate_prompt_tokens(&identity, 20, 1_000);
    assert_eq!(estimate.total_tokens, 130);

    // Hard cap at 80% of 250 is 200 tokens; both flags stay clear at 130 tokens.
    let decision = calibrator.evaluate_preflight(&estimate, 500, 80, 0);
    assert_eq!(decision.effective_window_tokens, 250);
    assert_eq!(decision.estimated_tokens, 130);
    assert!(!decision.needs_compaction);
    assert!(!decision.exceeds_hard_cap);

    // Trigger boundary is strict `>`, hard cap boundary is `>=`, both on estimate.total_tokens.
    let at_trigger = calibrator.evaluate_preflight(&estimate, 130, 80, 0);
    assert_eq!(at_trigger.estimated_tokens, 130);
    assert!(!at_trigger.needs_compaction);
    assert!(!at_trigger.exceeds_hard_cap);

    let above_trigger = calibrator.evaluate_preflight(&estimate, 129, 80, 0);
    assert_eq!(above_trigger.estimated_tokens, 130);
    assert!(above_trigger.needs_compaction);
    assert!(!above_trigger.exceeds_hard_cap);

    // 52% of 250 is exactly 130 -> hard cap reached with the same total.
    let hard = calibrator.evaluate_preflight(&estimate, 500, 52, 0);
    assert_eq!(hard.estimated_tokens, 130);
    assert!(hard.exceeds_hard_cap);
    assert!(!hard.needs_compaction);

    // Shared peer consumption shrinks the effective window without recomputing the estimate.
    calibrator.set_window_semantics(ContextWindowSemantics::Shared);
    let shared = calibrator.evaluate_preflight(&estimate, 100, 80, 100);
    assert_eq!(shared.effective_window_tokens, 150);
    assert_eq!(shared.estimated_tokens, 130);
    assert!(shared.exceeds_hard_cap);
    assert!(shared.needs_compaction);
}
