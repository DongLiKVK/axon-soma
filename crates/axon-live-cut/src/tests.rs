use axon_cache::{CacheBreakpointPolicy, compute_prefix_fingerprint};
use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, ProtocolError, ProtocolVersion, ProviderCapabilities,
    SegmentKind, SessionMode, ToolAccessMode, ToolSchema, TrustTier,
};
use axon_session::SessionSnapshot;
use serde_json::json;
use uuid::Uuid;

use crate::{
    CompactionRequest, CompactionTriggerDecision, LiveCutError, LiveCutPolicy,
    compact_from_snapshot, compact_prompt, evaluate_trigger,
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

fn base_request(
    segments: Vec<CanonicalSegment>,
    watermark: Option<ConfirmedWatermark>,
) -> CompactionRequest {
    CompactionRequest {
        session_id: "sess-live-cut-1".to_string(),
        session_mode: SessionMode::WarmSession,
        model_id: "gemini-2.5-pro".to_string(),
        provider_id: "google".to_string(),
        turn_index: 5,
        segments,
        active_tools: Vec::new(),
        confirmed_watermark: watermark,
        capabilities: Some(ProviderCapabilities {
            supports_prefix_cache: Some(true),
            min_cacheable_prefix_tokens: Some(4),
            ..ProviderCapabilities::default()
        }),
        previous_plan_id: Some(Uuid::from_u128(42)),
    }
}

fn tool(name: &str) -> ToolSchema {
    ToolSchema {
        name: name.to_string(),
        description: "test tool".to_string(),
        access_mode: ToolAccessMode::ReadOnly,
        input_schema: json!({"type": "object"}),
        idempotent: true,
    }
}

#[test]
fn pass_through_below_threshold() {
    let segments = vec![
        seg(
            "sys-0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "system prompt",
        ),
        seg(
            "u-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "hello",
        ),
        seg(
            "a-1",
            SegmentKind::AssistantMessage,
            TrustTier::Agent,
            false,
            "hi there",
        ),
    ];
    let policy = LiveCutPolicy::default();
    let decision = evaluate_trigger(&segments, &policy).expect("evaluate trigger");
    assert!(matches!(
        decision,
        CompactionTriggerDecision::NotNeeded { .. }
    ));

    let req = base_request(segments, None);
    let out = compact_prompt(&req, &policy, &CacheBreakpointPolicy::default()).expect("compact");
    assert!(!out.report.triggered);
    assert_eq!(out.report.folded_segment_count, 0);
    assert_eq!(out.report.segments_before, 3);
    assert_eq!(out.report.segments_after, 3);
    assert!(out.summary_segment.is_none());
    assert!(out.report.prefix_preserved);
    assert_eq!(out.plan.reused_from_plan_id, req.previous_plan_id);
}

#[test]
fn over_threshold_folds_middle_while_preserving_watermark_prefix() {
    let prefix = vec![
        seg(
            "sys-0",
            SegmentKind::System,
            TrustTier::User,
            true,
            &"S".repeat(120),
        ),
        seg(
            "u-0",
            SegmentKind::UserMessage,
            TrustTier::User,
            true,
            &"P".repeat(120),
        ),
    ];
    let prefix_fp = compute_prefix_fingerprint(&prefix);
    let watermark = ConfirmedWatermark {
        turn_index: 2,
        prefix_sha256: prefix_fp.prefix_sha256.clone(),
        confirmed_segment_count: 2,
    };

    let mut segments = prefix.clone();
    for i in 1..=4 {
        segments.push(seg(
            &format!("mid-{i}"),
            SegmentKind::ToolOutput,
            TrustTier::Tool,
            false,
            &format!("middle payload {i} {}", "M".repeat(80)),
        ));
    }
    segments.push(seg(
        "tail-1",
        SegmentKind::UserMessage,
        TrustTier::User,
        false,
        "recent user",
    ));
    segments.push(seg(
        "tail-2",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        false,
        "recent reply",
    ));

    let policy = LiveCutPolicy {
        trigger_total_tokens: 100,
        target_total_tokens: 80,
        preserve_recent_tail_segments: 2,
        chars_per_token_estimate: 4,
        max_summary_bytes: 512,
        preserve_confirmed_prefix: true,
    };
    let req = base_request(segments, Some(watermark));
    let out = compact_prompt(&req, &policy, &CacheBreakpointPolicy::default()).expect("compact");

    assert!(out.report.triggered);
    assert_eq!(out.report.segments_before, 8);
    assert_eq!(out.report.segments_after, 5);
    assert_eq!(out.report.folded_segment_count, 4);
    assert_eq!(out.report.protected_prefix_segments, 2);
    assert_eq!(out.report.preserved_tail_segments, 2);
    assert!(out.report.prefix_preserved);
    assert_eq!(out.plan.prefix_sha256, prefix_fp.prefix_sha256);
    assert_eq!(out.plan.stable_prefix_segments, prefix);
    assert_eq!(out.plan.reused_from_plan_id, req.previous_plan_id);

    // Determinism check: identical inputs produce identical plan_id & plan_fingerprint.
    let out2 = compact_prompt(&req, &policy, &CacheBreakpointPolicy::default()).expect("compact 2");
    assert_eq!(out.plan.plan_id, out2.plan.plan_id);
    assert_eq!(out.plan.plan_fingerprint, out2.plan.plan_fingerprint);
}

#[test]
fn summary_segment_has_expected_metadata_and_id() {
    let segments = vec![
        seg(
            "sys-0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "system",
        ),
        seg(
            "m-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            &"A".repeat(200),
        ),
        seg(
            "m-2",
            SegmentKind::AssistantMessage,
            TrustTier::Agent,
            false,
            &"B".repeat(200),
        ),
        seg(
            "t-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "tail",
        ),
    ];
    let policy = LiveCutPolicy {
        trigger_total_tokens: 50,
        target_total_tokens: 40,
        preserve_recent_tail_segments: 1,
        chars_per_token_estimate: 4,
        max_summary_bytes: 1024,
        preserve_confirmed_prefix: true,
    };
    let req = base_request(segments, None);
    let out = compact_prompt(&req, &policy, &CacheBreakpointPolicy::default()).expect("compact");
    let summary = out.summary_segment.expect("summary segment must exist");

    assert_eq!(summary.segment_id, "live-cut-summary-t5-n2");
    assert_eq!(summary.kind, SegmentKind::CompactedSummary);
    assert_eq!(summary.trust_tier, TrustTier::Agent);
    assert!(!summary.cacheable);
    assert_eq!(out.plan.dynamic_suffix_segments[0], summary);
}

#[test]
fn watermark_mismatch_and_invalid_hex_return_watermark_violation() {
    let segments = vec![
        seg(
            "sys-0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "system",
        ),
        seg(
            "u-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "hello",
        ),
    ];
    let policy = LiveCutPolicy::default();

    let bad_hex = ConfirmedWatermark {
        turn_index: 3,
        prefix_sha256: "NOT-A-VALID-HEX".to_string(),
        confirmed_segment_count: 1,
    };
    let err = compact_prompt(
        &base_request(segments.clone(), Some(bad_hex)),
        &policy,
        &CacheBreakpointPolicy::default(),
    )
    .expect_err("invalid hex must fail");
    assert!(matches!(
        err,
        LiveCutError::WatermarkViolation { turn_index: 3, .. }
    ));

    let wrong_digest = ConfirmedWatermark {
        turn_index: 4,
        prefix_sha256: "0".repeat(64),
        confirmed_segment_count: 1,
    };
    let err = compact_prompt(
        &base_request(segments, Some(wrong_digest)),
        &policy,
        &CacheBreakpointPolicy::default(),
    )
    .expect_err("mismatched digest must fail");
    assert!(matches!(
        err,
        LiveCutError::WatermarkViolation { turn_index: 4, .. }
    ));
}

#[test]
fn multibyte_utf8_summary_truncation_is_char_boundary_safe() {
    let cjk = "你好世界🚀测试文本".repeat(30);
    let segments = vec![
        seg("sys-0", SegmentKind::System, TrustTier::User, true, "sys"),
        seg(
            "m-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            &cjk,
        ),
        seg(
            "t-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "end",
        ),
    ];
    let policy = LiveCutPolicy {
        trigger_total_tokens: 10,
        target_total_tokens: 5,
        preserve_recent_tail_segments: 1,
        chars_per_token_estimate: 4,
        max_summary_bytes: 73,
        preserve_confirmed_prefix: true,
    };
    let out = compact_prompt(
        &base_request(segments, None),
        &policy,
        &CacheBreakpointPolicy::default(),
    )
    .expect("compact multibyte");
    let summary = out.summary_segment.expect("summary");
    assert!(summary.content.len() <= 73);
    assert!(std::str::from_utf8(summary.content.as_bytes()).is_ok());
}

#[test]
fn forbidden_legacy_tools_return_protocol_error() {
    let segments = vec![seg(
        "sys-0",
        SegmentKind::System,
        TrustTier::User,
        true,
        "sys",
    )];
    let policy = LiveCutPolicy::default();

    for forbidden in ["FastCtx", "ops_job_start"] {
        let mut req = base_request(segments.clone(), None);
        req.active_tools = vec![tool(forbidden)];
        let err = compact_prompt(&req, &policy, &CacheBreakpointPolicy::default())
            .expect_err("forbidden tool must be rejected");
        assert!(matches!(
            err,
            LiveCutError::Protocol(ProtocolError::ForbiddenLegacyIdentifier { .. })
        ));
    }
}

#[test]
fn compact_from_snapshot_uses_snapshot_fields_and_watermark() {
    let prefix = vec![seg(
        "sys-0",
        SegmentKind::System,
        TrustTier::User,
        true,
        "stable",
    )];
    let prefix_fp = compute_prefix_fingerprint(&prefix);
    let snapshot = SessionSnapshot {
        session_id: "snap-sess-9".to_string(),
        protocol_version: ProtocolVersion::CURRENT,
        model_id: "gemini-2.5-pro".to_string(),
        provider_id: "google".to_string(),
        mode: SessionMode::ResumedSession,
        last_seq: 12,
        confirmed_watermark: Some(ConfirmedWatermark {
            turn_index: 3,
            prefix_sha256: prefix_fp.prefix_sha256.clone(),
            confirmed_segment_count: 1,
        }),
        record_count: 12,
    };

    let segments = vec![
        prefix[0].clone(),
        seg(
            "m-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            &"X".repeat(160),
        ),
        seg(
            "t-1",
            SegmentKind::AssistantMessage,
            TrustTier::Agent,
            false,
            "tail",
        ),
    ];
    let policy = LiveCutPolicy {
        trigger_total_tokens: 20,
        target_total_tokens: 15,
        preserve_recent_tail_segments: 1,
        chars_per_token_estimate: 4,
        max_summary_bytes: 256,
        preserve_confirmed_prefix: true,
    };
    let out = compact_from_snapshot(
        &snapshot,
        segments,
        vec![tool("read_file")],
        None,
        Some(Uuid::from_u128(99)),
        4,
        &policy,
        &CacheBreakpointPolicy::default(),
    )
    .expect("compact from snapshot");

    assert_eq!(out.plan.session_id, "snap-sess-9");
    assert_eq!(out.plan.session_mode, SessionMode::ResumedSession);
    assert_eq!(out.plan.prefix_sha256, prefix_fp.prefix_sha256);
    assert_eq!(out.report.folded_segment_count, 1);
    assert!(out.summary_segment.is_some());
}

#[test]
fn fully_protected_window_folds_zero_segments_even_when_triggered() {
    let segments = vec![
        seg(
            "sys-0",
            SegmentKind::System,
            TrustTier::User,
            true,
            &"A".repeat(120),
        ),
        seg(
            "u-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            true,
            &"B".repeat(120),
        ),
        seg(
            "a-1",
            SegmentKind::AssistantMessage,
            TrustTier::Agent,
            false,
            &"C".repeat(120),
        ),
    ];
    let prefix_fp = compute_prefix_fingerprint(&segments[..2]);
    let watermark = ConfirmedWatermark {
        turn_index: 2,
        prefix_sha256: prefix_fp.prefix_sha256,
        confirmed_segment_count: 2,
    };
    let policy = LiveCutPolicy {
        trigger_total_tokens: 10,
        target_total_tokens: 5,
        preserve_recent_tail_segments: 2,
        chars_per_token_estimate: 4,
        max_summary_bytes: 256,
        preserve_confirmed_prefix: true,
    };
    let out = compact_prompt(
        &base_request(segments, Some(watermark)),
        &policy,
        &CacheBreakpointPolicy::default(),
    )
    .expect("fully protected compact");

    assert!(out.report.triggered);
    assert_eq!(out.report.folded_segment_count, 0);
    assert_eq!(out.report.segments_before, 3);
    assert_eq!(out.report.segments_after, 3);
    assert!(out.summary_segment.is_none());
    assert!(out.report.prefix_preserved);
}
