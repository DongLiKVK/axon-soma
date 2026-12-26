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

fn sample_call_record(
    call_id: &str,
    model_id: &str,
    purpose: CallUsagePurpose,
    provenance: UsageProvenance,
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    estimated_cost_usd: Option<f64>,
) -> CallUsageRecord {
    CallUsageRecord {
        call_id: call_id.to_string(),
        session_id: "sess-1".to_string(),
        turn_index: 1,
        round_index: 0,
        purpose,
        provider_id: "provider-a".to_string(),
        model_id: model_id.to_string(),
        api_format: "openai_responses".to_string(),
        input_tokens,
        cached_input_tokens,
        cache_creation_tokens: Some(10),
        output_tokens,
        reasoning_tokens: Some(5),
        latency_ms: 120,
        provenance,
        estimated_cost_usd,
        timestamp_ms: 1_700_000_000_000,
    }
}

#[test]
fn call_history_fifo_cap_at_default_500_and_resize_clamping() {
    assert_eq!(DEFAULT_MAX_CALL_HISTORY, 500);
    let mut ledger = unlimited();
    for i in 0..505usize {
        ledger.record_call_usage(sample_call_record(
            &format!("call-{i}"),
            "gpt-5",
            CallUsagePurpose::Turn,
            RealProviderReceipt,
            Some(100),
            Some(50),
            Some(20),
            Some(0.01),
        ));
    }

    assert_eq!(ledger.call_history().len(), DEFAULT_MAX_CALL_HISTORY);
    assert_eq!(ledger.call_history().first().unwrap().call_id, "call-5");
    assert_eq!(ledger.call_history().last().unwrap().call_id, "call-504");

    // Shrinking trims oldest entries immediately.
    ledger.set_max_call_history(3);
    assert_eq!(ledger.call_history().len(), 3);
    assert_eq!(ledger.call_history()[0].call_id, "call-502");
    assert_eq!(ledger.call_history()[2].call_id, "call-504");

    // Clamping to >= 1 prevents zero-capacity history.
    ledger.set_max_call_history(0);
    assert_eq!(ledger.call_history().len(), 1);
    assert_eq!(ledger.call_history()[0].call_id, "call-504");

    ledger.record_call_usage(sample_call_record(
        "call-505",
        "gpt-5",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        Some(10),
        None,
        Some(5),
        None,
    ));
    assert_eq!(ledger.call_history().len(), 1);
    assert_eq!(ledger.call_history()[0].call_id, "call-505");
}

#[test]
fn usage_breakdown_cache_hit_rates_handle_zero_denominator_and_provenance_isolation() {
    let mut ledger = unlimited();

    // Empty ledger: both hit rates and cost must be None.
    let empty = ledger.usage_breakdown();
    assert_eq!(empty.total_calls, 0);
    assert_eq!(empty.overall_cache_hit_rate_pct, None);
    assert_eq!(empty.real_cache_hit_rate_pct, None);
    assert_eq!(empty.total_estimated_cost_usd, None);
    assert!(empty.by_model.is_empty());
    assert!(empty.by_purpose.is_empty());

    // Zero / missing input tokens: hit rates stay None (never NaN or Inf).
    ledger.record_call_usage(sample_call_record(
        "zero-in",
        "gpt-5",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        None,
        None,
        Some(50),
        None,
    ));
    let zero_in = ledger.usage_breakdown();
    assert_eq!(zero_in.overall_cache_hit_rate_pct, None);
    assert_eq!(zero_in.real_cache_hit_rate_pct, None);

    // Simulated call with 90% cache hit rate must NOT populate real_cache_hit_rate_pct.
    ledger.record_call_usage(sample_call_record(
        "sim-1",
        "gpt-5",
        CallUsagePurpose::ToolRound,
        SimulatedMockServer,
        Some(1_000),
        Some(900),
        Some(100),
        Some(0.50),
    ));
    let sim_only = ledger.usage_breakdown();
    assert_eq!(sim_only.real_billed_calls, 1);
    assert_eq!(sim_only.simulated_calls, 1);
    assert!((sim_only.overall_cache_hit_rate_pct.unwrap() - 90.0).abs() < 1e-9);
    assert_eq!(sim_only.real_cache_hit_rate_pct, None);

    // Real call with 25% cache hit rate: real hit rate is 25%, overall is (900+250)/(1000+1000) = 57.5%.
    ledger.record_call_usage(sample_call_record(
        "real-1",
        "gpt-5",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        Some(1_000),
        Some(250),
        Some(200),
        Some(0.25),
    ));
    let mixed = ledger.usage_breakdown();
    assert_eq!(mixed.real_billed_calls, 2);
    assert_eq!(mixed.simulated_calls, 1);
    assert!((mixed.overall_cache_hit_rate_pct.unwrap() - 57.5).abs() < 1e-9);
    assert!((mixed.real_cache_hit_rate_pct.unwrap() - 25.0).abs() < 1e-9);
    assert!((mixed.total_estimated_cost_usd.unwrap() - 0.75).abs() < 1e-9);
}

#[test]
fn usage_breakdown_aggregates_by_model_and_purpose_deterministically() {
    let mut ledger = unlimited();
    ledger.record_call_usage(sample_call_record(
        "c1",
        "model-b",
        CallUsagePurpose::Subagent,
        RealProviderReceipt,
        Some(400),
        Some(100),
        Some(50),
        Some(0.10),
    ));
    ledger.record_call_usage(sample_call_record(
        "c2",
        "model-a",
        CallUsagePurpose::Turn,
        SimulatedMockServer,
        Some(200),
        Some(50),
        Some(25),
        None,
    ));
    ledger.record_call_usage(sample_call_record(
        "c3",
        "model-b",
        CallUsagePurpose::CompactionSummary,
        EstimatedUnavailable,
        Some(300),
        Some(0),
        Some(75),
        Some(0.05),
    ));
    ledger.record_call_usage(sample_call_record(
        "c4",
        "model-a",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        Some(600),
        Some(300),
        Some(100),
        None,
    ));

    let breakdown = ledger.usage_breakdown();
    assert_eq!(breakdown.total_calls, 4);
    assert_eq!(breakdown.real_billed_calls, 2);
    assert_eq!(breakdown.simulated_calls, 1);
    assert_eq!(breakdown.estimated_calls, 1);
    assert_eq!(breakdown.total_input_tokens, 1_500);
    assert_eq!(breakdown.total_cached_input_tokens, 450);
    assert_eq!(breakdown.total_cache_creation_tokens, 40);
    assert_eq!(breakdown.total_output_tokens, 250);
    assert_eq!(breakdown.total_reasoning_tokens, 20);
    assert!((breakdown.total_estimated_cost_usd.unwrap() - 0.15).abs() < 1e-9);

    // by_model is deterministically ordered by model_id (BTreeMap).
    assert_eq!(breakdown.by_model.len(), 2);
    assert_eq!(breakdown.by_model[0].model_id, "model-a");
    assert_eq!(breakdown.by_model[0].calls, 2);
    assert_eq!(breakdown.by_model[0].input_tokens, 800);
    assert_eq!(breakdown.by_model[0].cached_input_tokens, 350);
    assert_eq!(breakdown.by_model[0].output_tokens, 125);
    assert_eq!(breakdown.by_model[0].reasoning_tokens, 10);
    assert_eq!(breakdown.by_model[0].estimated_cost_usd, None);
    assert_eq!(breakdown.by_model[0].real_billed_calls, 1);
    assert_eq!(breakdown.by_model[0].simulated_calls, 1);

    assert_eq!(breakdown.by_model[1].model_id, "model-b");
    assert_eq!(breakdown.by_model[1].calls, 2);
    assert_eq!(breakdown.by_model[1].input_tokens, 700);
    assert_eq!(breakdown.by_model[1].cached_input_tokens, 100);
    assert_eq!(breakdown.by_model[1].output_tokens, 125);
    assert_eq!(breakdown.by_model[1].reasoning_tokens, 10);
    assert!((breakdown.by_model[1].estimated_cost_usd.unwrap() - 0.15).abs() < 1e-9);
    assert_eq!(breakdown.by_model[1].real_billed_calls, 1);
    assert_eq!(breakdown.by_model[1].simulated_calls, 0);

    // by_purpose is deterministically ordered by CallUsagePurpose (Turn, CompactionSummary, Subagent).
    assert_eq!(breakdown.by_purpose.len(), 3);
    assert_eq!(breakdown.by_purpose[0].purpose, CallUsagePurpose::Turn);
    assert_eq!(breakdown.by_purpose[0].calls, 2);
    assert_eq!(breakdown.by_purpose[0].estimated_cost_usd, None);

    assert_eq!(
        breakdown.by_purpose[1].purpose,
        CallUsagePurpose::CompactionSummary
    );
    assert_eq!(breakdown.by_purpose[1].calls, 1);
    assert!((breakdown.by_purpose[1].estimated_cost_usd.unwrap() - 0.05).abs() < 1e-9);

    assert_eq!(breakdown.by_purpose[2].purpose, CallUsagePurpose::Subagent);
    assert_eq!(breakdown.by_purpose[2].calls, 1);
    assert!((breakdown.by_purpose[2].estimated_cost_usd.unwrap() - 0.10).abs() < 1e-9);
}

#[test]
fn call_usage_record_and_breakdown_serde_roundtrip() {
    let rec_without_cost = sample_call_record(
        "serde-1",
        "claude-sonnet",
        CallUsagePurpose::CompactionSummary,
        RealProviderReceipt,
        Some(500),
        Some(200),
        Some(80),
        None,
    );
    let json_val = serde_json::to_value(&rec_without_cost).expect("serialize record");
    assert_eq!(json_val["purpose"], "compaction_summary");
    assert!(json_val.get("estimated_cost_usd").is_none());
    let decoded: CallUsageRecord = serde_json::from_value(json_val).expect("deserialize record");
    assert_eq!(decoded, rec_without_cost);

    let mut ledger = unlimited();
    ledger.record_call_usage(rec_without_cost);
    let breakdown = ledger.usage_breakdown();
    let encoded_breakdown = serde_json::to_string(&breakdown).expect("serialize breakdown");
    let decoded_breakdown: UsageBreakdown =
        serde_json::from_str(&encoded_breakdown).expect("deserialize breakdown");
    assert_eq!(decoded_breakdown, breakdown);
}

#[test]
fn pricing_catalog_builtin_covers_vendors_snapshots_and_unknown_models() {
    let catalog = ModelPricingCatalog::builtin();
    assert!(!catalog.is_empty());

    // Exact matches across all four vendor families
    assert!(catalog.lookup("claude-sonnet-4-5").is_some());
    assert!(catalog.lookup("claude-opus-4-6").is_some());
    assert!(catalog.lookup("gpt-5").is_some());
    assert!(catalog.lookup("gpt-4o-mini").is_some());
    assert!(catalog.lookup("gemini-2.5-pro").is_some());
    assert!(catalog.lookup("gemini-2.5-flash").is_some());
    assert!(catalog.lookup("deepseek-chat").is_some());
    assert!(catalog.lookup("deepseek-reasoner").is_some());

    // Case/namespace normalization and versioned snapshot matching
    assert_eq!(
        catalog.lookup("anthropic/claude-sonnet-4-5-20250929"),
        catalog.lookup("claude-sonnet-4-5")
    );
    assert_eq!(
        catalog.lookup("models/gemini-2.5-pro-001"),
        catalog.lookup("gemini-2.5-pro")
    );
    assert_eq!(
        catalog.lookup("GPT-4.1-mini-2025-04-14"),
        catalog.lookup("gpt-4.1-mini")
    );
    assert_eq!(
        catalog.lookup("gemini-2.5-flash-preview-05-20"),
        catalog.lookup("gemini-2.5-flash")
    );

    // Unknown or custom-suffixed models MUST return None (no fabricated rates)
    assert!(catalog.lookup("unknown-model-2026").is_none());
    assert!(
        catalog
            .lookup("claude-sonnet-4-5-custom-internal")
            .is_none()
    );
    assert!(catalog.lookup("   ").is_none());
}

#[test]
fn pricing_catalog_json_overrides_flat_wrapped_and_validation() {
    let flat_json = r#"{
        "custom-local-llm": {
            "input_per_1m": 0.5,
            "cached_input_per_1m": 0.1,
            "cache_write_per_1m": 0.6,
            "output_per_1m": 1.5
        }
    }"#;
    let catalog = ModelPricingCatalog::from_builtin_with_json_overrides(flat_json)
        .expect("flat overrides ok");
    let custom = catalog
        .lookup("CUSTOM-LOCAL-LLM")
        .expect("custom model present");
    assert!((custom.output_per_1m - 1.5).abs() < 1e-12);

    let wrapped_json = r#"{
        "models": {
            "gpt-5": {
                "input_per_1m": 9.0,
                "cached_input_per_1m": 0.9,
                "cache_write_per_1m": 9.0,
                "output_per_1m": 18.0
            }
        }
    }"#;
    let mut wrapped_cat = ModelPricingCatalog::builtin();
    let count = wrapped_cat
        .apply_json_overrides(wrapped_json)
        .expect("wrapped overrides ok");
    assert_eq!(count, 1);
    assert!((wrapped_cat.lookup("gpt-5").unwrap().input_per_1m - 9.0).abs() < 1e-12);

    // Reject negative price and empty model ID
    let bad_price = r#"{"bad-m":{"input_per_1m":-1.0,"cached_input_per_1m":0.0,"cache_write_per_1m":0.0,"output_per_1m":1.0}}"#;
    assert!(matches!(
        ModelPricingCatalog::from_builtin_with_json_overrides(bad_price),
        Err(PricingError::InvalidPrice { .. })
    ));
    let empty_id = r#"{"  ":{"input_per_1m":1.0,"cached_input_per_1m":0.0,"cache_write_per_1m":0.0,"output_per_1m":1.0}}"#;
    assert!(matches!(
        ModelPricingCatalog::from_builtin_with_json_overrides(empty_id),
        Err(PricingError::EmptyModelId)
    ));
    assert!(matches!(
        ModelPricingCatalog::from_builtin_with_json_overrides("not json"),
        Err(PricingError::MalformedJson(_))
    ));
}

#[test]
fn compute_effective_billed_tokens_handles_cache_and_missing_fields() {
    // OpenAI / Gemini style: total input includes cached tokens
    let openai = compute_effective_billed_tokens(Some(1_000), Some(750), None, Some(200));
    assert_eq!(openai.uncached_input_tokens, 250);
    assert_eq!(openai.cached_input_tokens, 750);
    assert_eq!(openai.cache_write_tokens, 0);
    assert_eq!(openai.output_tokens, 200);
    assert_eq!(openai.total_input_tokens, 1_000);
    assert_eq!(openai.effective_total_tokens, 1_200);

    // Anthropic style: total input includes uncached + cache_read + cache_creation
    let anthropic = compute_effective_billed_tokens(Some(1_500), Some(1_000), Some(300), Some(100));
    assert_eq!(anthropic.uncached_input_tokens, 200);
    assert_eq!(anthropic.cached_input_tokens, 1_000);
    assert_eq!(anthropic.cache_write_tokens, 300);
    assert_eq!(anthropic.output_tokens, 100);
    assert_eq!(anthropic.effective_total_tokens, 1_600);

    // Missing total_input infers from cached + cache_write without underflow
    let inferred = compute_effective_billed_tokens(None, Some(400), Some(100), Some(50));
    assert_eq!(inferred.total_input_tokens, 500);
    assert_eq!(inferred.uncached_input_tokens, 0);
    assert_eq!(inferred.effective_total_tokens, 550);

    // Receipt with only uncached + cached + output
    let r = ProviderUsageReceipt {
        total_input_tokens: None,
        cached_input_tokens: Some(300),
        uncached_input_tokens: Some(200),
        cache_creation_input_tokens: Some(100),
        output_tokens: Some(40),
        provenance: RealProviderReceipt,
        raw_source: Some("anthropic_messages:prod".to_string()),
    };
    let from_r = EffectiveBilledTokens::from_receipt(&r);
    assert_eq!(from_r.total_input_tokens, 600);
    assert_eq!(from_r.uncached_input_tokens, 200);
    assert_eq!(from_r.effective_total_tokens, 640);
}

#[test]
fn pricing_enforces_provenance_iron_law_strictly() {
    let catalog = ModelPricingCatalog::builtin();

    let real_rec = sample_call_record(
        "real-1",
        "claude-sonnet-4-5",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        Some(1_000_000),
        Some(500_000),
        Some(100_000),
        None,
    );
    let mut real_with_write = real_rec.clone();
    real_with_write.cache_creation_tokens = Some(200_000);
    // uncached = 300k * $3 = $0.90
    // cached = 500k * $0.30 = $0.15
    // write = 200k * $3.75 = $0.75
    // output = 100k * $15 = $1.50
    // total = $3.30
    let cost = catalog
        .estimate_call_cost_usd(&real_with_write)
        .expect("real known model priced");
    assert!((cost - 3.30).abs() < 1e-9, "unexpected cost: {cost}");

    // Mock and Estimated ALWAYS return None
    let mut sim_rec = real_with_write.clone();
    sim_rec.provenance = SimulatedMockServer;
    assert_eq!(catalog.estimate_call_cost_usd(&sim_rec), None);

    let mut est_rec = real_with_write.clone();
    est_rec.provenance = EstimatedUnavailable;
    assert_eq!(catalog.estimate_call_cost_usd(&est_rec), None);

    // Unknown model returns None
    let mut unknown_rec = real_with_write.clone();
    unknown_rec.model_id = "unlisted-model-x".to_string();
    assert_eq!(catalog.estimate_call_cost_usd(&unknown_rec), None);

    // All-None token fields return None
    let mut empty_tokens = sample_call_record(
        "empty-1",
        "claude-sonnet-4-5",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        None,
        None,
        None,
        None,
    );
    empty_tokens.cache_creation_tokens = None;
    assert_eq!(catalog.estimate_call_cost_usd(&empty_tokens), None);

    // Spoofed raw_source on ProviderUsageReceipt returns None
    let spoofed = ProviderUsageReceipt {
        total_input_tokens: Some(1_000),
        cached_input_tokens: Some(0),
        uncached_input_tokens: Some(1_000),
        cache_creation_input_tokens: None,
        output_tokens: Some(100),
        provenance: RealProviderReceipt,
        raw_source: Some("openai_compat:mock-proxy".to_string()),
    };
    assert_eq!(catalog.estimate_receipt_cost_usd("gpt-5", &spoofed), None);
}

#[test]
fn record_call_usage_priced_populates_cost_and_breakdown() {
    let catalog = ModelPricingCatalog::builtin();
    let mut ledger = unlimited();

    let real = sample_call_record(
        "p-real",
        "gpt-5",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        Some(1_000_000),
        Some(800_000),
        Some(100_000),
        None,
    );
    let outcome_real = ledger
        .record_call_usage_priced(real, &catalog)
        .expect("priced real ok");
    // uncached = 200k * $1.25 = $0.25; cached = 800k * $0.125 = $0.10; output = 100k * $10 = $1.00
    assert!((outcome_real.computed_cost_usd.unwrap() - 1.35).abs() < 1e-9);
    assert!((outcome_real.cumulative_real_cost_usd - 1.35).abs() < 1e-9);
    assert!(!outcome_real.hard_cost_limit_tripped);

    // Simulated record with pre-filled fake cost MUST have estimated_cost_usd scrubbed to None
    let sim = sample_call_record(
        "p-sim",
        "gpt-5",
        CallUsagePurpose::Turn,
        SimulatedMockServer,
        Some(1_000_000),
        Some(0),
        Some(100_000),
        Some(999.0),
    );
    let outcome_sim = ledger
        .record_call_usage_priced(sim, &catalog)
        .expect("sim ok");
    assert_eq!(outcome_sim.computed_cost_usd, None);
    assert!((outcome_sim.cumulative_real_cost_usd - 1.35).abs() < 1e-9);
    assert_eq!(ledger.call_history()[1].estimated_cost_usd, None);

    let breakdown = ledger.usage_breakdown();
    assert!((breakdown.total_estimated_cost_usd.unwrap() - 1.35).abs() < 1e-9);
}

#[test]
fn hard_cost_usd_limit_trips_atomically_for_real_and_ignores_mock() {
    let catalog = ModelPricingCatalog::builtin();
    let mut ledger = unlimited()
        .with_hard_cost_usd_limit(2.00)
        .expect("valid usd limit");

    let real_1 = sample_call_record(
        "hc-1",
        "gpt-5",
        CallUsagePurpose::Turn,
        RealProviderReceipt,
        Some(1_000_000),
        Some(800_000),
        Some(100_000),
        None,
    );
    let out1 = ledger
        .record_call_usage_priced(real_1.clone(), &catalog)
        .expect("first real call within limit");
    assert!((out1.cumulative_real_cost_usd - 1.35).abs() < 1e-9);
    assert!(!out1.hard_cost_limit_tripped);

    // Simulated call with huge tokens must NEVER trip the hard USD limit
    let sim_huge = sample_call_record(
        "hc-sim",
        "claude-opus-4-1",
        CallUsagePurpose::Turn,
        SimulatedMockServer,
        Some(10_000_000),
        Some(0),
        Some(1_000_000),
        Some(500.0),
    );
    let out_sim = ledger
        .record_call_usage_priced(sim_huge, &catalog)
        .expect("mock must never trip limit");
    assert_eq!(out_sim.computed_cost_usd, None);
    assert!(!out_sim.hard_cost_limit_tripped);

    // Second real call ($1.35 + $1.35 = $2.70 > $2.00) rejected atomically
    let history_len_before = ledger.call_history().len();
    let err = ledger
        .record_call_usage_priced(real_1, &catalog)
        .expect_err("must trip hard cost limit");
    assert!(matches!(
        err,
        BudgetError::HardCostLimitExceeded {
            attempted_total_micros: 2_700_000,
            hard_limit_micros: 2_000_000,
        }
    ));
    assert_eq!(ledger.call_history().len(), history_len_before);
    assert!((ledger.cumulative_real_cost_usd() - 1.35).abs() < 1e-9);
}

#[test]
fn budget_limits_usd_helpers_and_cache_pricing_table_bridge() {
    let limits = BudgetLimits::default()
        .with_soft_cost_usd_limit(0.50)
        .expect("soft usd")
        .with_hard_cost_usd_limit(1.25)
        .expect("hard usd");
    assert_eq!(limits.soft_cost_micros_limit, Some(500_000));
    assert_eq!(limits.hard_cost_micros_limit, Some(1_250_000));
    assert!((limits.hard_cost_usd_limit().unwrap() - 1.25).abs() < 1e-12);

    assert!(matches!(
        BudgetLimits::default().with_hard_cost_usd_limit(-0.01),
        Err(BudgetError::InvalidLimits(_))
    ));
    assert!(matches!(
        BudgetLimits::default().with_hard_cost_usd_limit(f64::NAN),
        Err(BudgetError::InvalidLimits(_))
    ));

    let catalog = ModelPricingCatalog::builtin();
    let table = catalog.to_cache_pricing_table();
    assert!(table.contains_key("claude-sonnet-4-5"));
    assert_eq!(
        table["claude-sonnet-4-5"].cached_input_price_per_million_usd,
        0.30
    );
}

#[test]
fn cumulative_real_cost_persists_across_fifo_call_history_eviction() {
    let catalog = ModelPricingCatalog::builtin();
    let mut ledger = unlimited()
        .with_hard_cost_usd_limit(2.50)
        .expect("valid limit");
    ledger.set_max_call_history(1);

    let call = |id: &str| {
        sample_call_record(
            id,
            "gpt-5",
            CallUsagePurpose::Turn,
            RealProviderReceipt,
            Some(1_000_000),
            Some(800_000),
            Some(100_000),
            None,
        )
    };

    // Call 1: $1.35 retained
    ledger
        .record_call_usage_priced(call("ev-1"), &catalog)
        .expect("call 1 ok");
    // Call 2 (sim): evicts call 1 from call_history, but cumulative real cost stays $1.35
    let sim = sample_call_record(
        "ev-sim",
        "gpt-5",
        CallUsagePurpose::Turn,
        SimulatedMockServer,
        Some(100),
        Some(0),
        Some(10),
        None,
    );
    ledger
        .record_call_usage_priced(sim, &catalog)
        .expect("sim ok");
    assert_eq!(ledger.call_history().len(), 1);
    assert_eq!(ledger.call_history()[0].call_id, "ev-sim");
    assert!((ledger.cumulative_real_cost_usd() - 1.35).abs() < 1e-9);

    // Call 3: $1.35 + $1.35 = $2.70 > $2.50 must still trip even after call 1 was evicted!
    assert!(matches!(
        ledger.record_call_usage_priced(call("ev-3"), &catalog),
        Err(BudgetError::HardCostLimitExceeded { .. })
    ));
}
