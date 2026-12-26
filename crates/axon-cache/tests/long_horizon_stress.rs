use axon_cache::{
    CacheBreakpointPolicy, CacheError, compute_prefix_fingerprint, diff_prefix_stability,
    plan_cache_breakpoints, verify_watermark_continuity,
};
use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, ProviderCapabilities, SegmentKind, ToolCallMeta,
    TrustTier,
};

fn seg(
    id: &str,
    kind: SegmentKind,
    tier: TrustTier,
    cacheable: bool,
    content: &str,
) -> CanonicalSegment {
    CanonicalSegment::new(id, kind, tier, cacheable, content, Vec::new())
}

fn tool_call_seg(turn: u64, round: usize) -> (CanonicalSegment, CanonicalSegment) {
    let call_id = format!("tc-t{turn}-r{round}");
    let mut assistant = seg(
        &format!("asst-t{turn}-r{round}"),
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        true,
        &format!("Calling tool read_file for turn {turn} round {round}"),
    );
    assistant.tool_calls = vec![ToolCallMeta {
        call_id: call_id.clone(),
        tool_name: "read_file".to_string(),
        arguments_json: format!(r#"{{"path":"src/mod_{turn}_{round}.rs"}}"#),
    }];
    let mut output = seg(
        &format!("tool-t{turn}-r{round}"),
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        true,
        &format!("tool output t={turn} r={round} payload={}", "x".repeat(180)),
    );
    output.tool_call_id = Some(call_id);
    output.tool_name = Some("read_file".to_string());
    (assistant, output)
}

#[test]
fn long_horizon_150_turn_watermark_zero_regression_and_prefix_stability() {
    let bp_policy = CacheBreakpointPolicy {
        max_breakpoints: 4,
        min_prefix_bytes: 128,
        chars_per_token_estimate: 4,
    };
    let caps = ProviderCapabilities {
        supports_prefix_cache: Some(true),
        min_cacheable_prefix_tokens: Some(8),
        ..ProviderCapabilities::default()
    };

    let mut segments = vec![
        seg(
            "sys-0",
            SegmentKind::System,
            TrustTier::User,
            true,
            &format!("You are Axon Soma. {}", "policy ".repeat(40)),
        ),
        seg(
            "dev-0",
            SegmentKind::Developer,
            TrustTier::User,
            true,
            &format!("Workspace rules. {}", "rule ".repeat(32)),
        ),
    ];

    let initial_fp = compute_prefix_fingerprint(&segments);
    let mut watermark = ConfirmedWatermark {
        turn_index: 0,
        prefix_sha256: initial_fp.prefix_sha256,
        confirmed_segment_count: segments.len(),
    };
    let mut prev_segments = segments.clone();
    let mut prev_confirmed_count = watermark.confirmed_segment_count;
    let mut peak_bp_plan_json_bytes = 0usize;

    for turn in 1..=150u64 {
        segments.push(seg(
            &format!("user-t{turn}"),
            SegmentKind::UserMessage,
            TrustTier::User,
            true,
            &format!("Turn {turn}: inspect module and report status."),
        ));
        for round in 0..2 {
            let (a, o) = tool_call_seg(turn, round);
            segments.push(a);
            segments.push(o);
        }

        // Verify zero regression on the previous confirmed watermark every turn.
        let verified_fp = verify_watermark_continuity(&watermark, &segments)
            .expect("confirmed watermark must hold across all 150 turns");
        assert_eq!(verified_fp.prefix_sha256, watermark.prefix_sha256);

        let diff = diff_prefix_stability(&prev_segments, &segments);
        assert!(
            diff.shared_prefix_segments >= watermark.confirmed_segment_count,
            "confirmed prefix drifted at turn {turn}"
        );
        assert!(
            !diff.is_stable && diff.first_drift_index == Some(prev_segments.len()),
            "append-only turn {turn} must only drift at tail"
        );

        let plan = plan_cache_breakpoints(&segments, &bp_policy, Some(&caps))
            .expect("breakpoint planning must succeed");
        assert!(plan.breakpoints.len() <= bp_policy.max_breakpoints);
        let plan_json_len = serde_json::to_vec(&plan).unwrap().len();
        peak_bp_plan_json_bytes = peak_bp_plan_json_bytes.max(plan_json_len);

        // Advance watermark monotonically every turn.
        let full_fp = compute_prefix_fingerprint(&segments);
        assert!(segments.len() > prev_confirmed_count);
        watermark = ConfirmedWatermark {
            turn_index: turn,
            prefix_sha256: full_fp.prefix_sha256,
            confirmed_segment_count: segments.len(),
        };
        prev_confirmed_count = watermark.confirmed_segment_count;
        prev_segments = segments.clone();
    }

    assert_eq!(watermark.turn_index, 150);
    assert_eq!(watermark.confirmed_segment_count, 2 + 150 * 5);
    // Serialized CacheBreakpointPlan stays bounded despite 750+ segments.
    assert!(peak_bp_plan_json_bytes < 128 * 1024);

    // Inject a prefix mutation and confirm continuity verification rejects it.
    let mut mutated = segments.clone();
    mutated[0] = seg(
        "sys-0",
        SegmentKind::System,
        TrustTier::User,
        true,
        "tampered system prompt",
    );
    assert!(matches!(
        verify_watermark_continuity(&watermark, &mutated),
        Err(CacheError::WatermarkContinuityMismatch { .. })
    ));

    // Inject truncation rollback and confirm rejection.
    let truncated = segments[..segments.len() - 1].to_vec();
    assert!(matches!(
        verify_watermark_continuity(&watermark, &truncated),
        Err(CacheError::WatermarkContinuityMismatch { .. })
    ));
}

#[test]
fn long_horizon_200_turn_compaction_prefix_stability_and_footprint_bounds() {
    let bp_policy = CacheBreakpointPolicy::default();
    let run_once = || {
        let prefix = vec![
            seg(
                "sys-anchor",
                SegmentKind::System,
                TrustTier::User,
                true,
                &"system-anchor-token ".repeat(64),
            ),
            seg(
                "dev-anchor",
                SegmentKind::Developer,
                TrustTier::User,
                true,
                &"developer-anchor-token ".repeat(64),
            ),
        ];
        let anchor_fp = compute_prefix_fingerprint(&prefix);
        let wm = ConfirmedWatermark {
            turn_index: 0,
            prefix_sha256: anchor_fp.prefix_sha256.clone(),
            confirmed_segment_count: prefix.len(),
        };

        let mut active = prefix;
        let mut last_plan = None;
        let mut peak_active_segments = 0usize;

        for turn in 1..=200u64 {
            active.push(seg(
                &format!("u-{turn}"),
                SegmentKind::UserMessage,
                TrustTier::User,
                false,
                &format!("request {turn}"),
            ));
            let (mut a, mut o) = tool_call_seg(turn, 0);
            a.cacheable = false;
            o.cacheable = false;
            active.push(a);
            active.push(o);

            // Simulate periodic suffix compaction that retains the confirmed prefix verbatim.
            if active.len() > 26 {
                let mut compacted = active[..wm.confirmed_segment_count].to_vec();
                compacted.push(seg(
                    &format!("summary-{turn}"),
                    SegmentKind::CompactedSummary,
                    TrustTier::Agent,
                    false,
                    &format!("compacted history through turn {turn}"),
                ));
                let tail_start = active.len() - 6;
                compacted.extend_from_slice(&active[tail_start..]);
                active = compacted;
            }

            let fp = verify_watermark_continuity(&wm, &active).unwrap();
            assert_eq!(fp.prefix_sha256, anchor_fp.prefix_sha256);

            let plan = plan_cache_breakpoints(&active, &bp_policy, None).unwrap();
            assert_eq!(plan.stable_prefix_segments, 2);
            assert_eq!(
                plan.prefix_fingerprint.prefix_sha256,
                anchor_fp.prefix_sha256
            );
            peak_active_segments = peak_active_segments.max(active.len());
            last_plan = Some(plan);
        }

        assert!(peak_active_segments <= 28);
        last_plan.unwrap()
    };

    let plan_a = run_once();
    let plan_b = run_once();
    assert_eq!(plan_a, plan_b);
}
