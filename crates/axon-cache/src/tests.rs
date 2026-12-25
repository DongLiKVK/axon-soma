use super::*;
use axon_protocol::{
    AttachmentRef, CanonicalSegment, ConfirmedWatermark, ProviderCapabilities, SegmentKind,
    TrustTier, sha256_hex,
};

fn mk_seg(id: &str, content: &str, cacheable: bool) -> CanonicalSegment {
    CanonicalSegment::new(
        id,
        SegmentKind::System,
        TrustTier::User,
        cacheable,
        content,
        Vec::new(),
    )
}

fn mk_att(id: &str, payload: &[u8]) -> AttachmentRef {
    AttachmentRef {
        id: id.to_string(),
        media_type: "text/plain".to_string(),
        sha256: sha256_hex(payload),
        byte_len: payload.len() as u64,
        uri: format!("mem://{id}"),
        trust_tier: TrustTier::User,
        label: Some(id.to_string()),
    }
}

#[test]
fn sha256_known_vector_and_prefix_fingerprint_determinism() {
    assert_eq!(
        sha256_hex(b"hello"),
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    let segs = [mk_seg("sys", "hello", true), mk_seg("dev", "world", true)];
    let fp1 = compute_prefix_fingerprint(&segs);
    let fp2 = compute_prefix_fingerprint(&segs);
    assert_eq!(fp1, fp2);
    assert_eq!(fp1.segment_count, 2);
    assert_eq!(fp1.segment_digests.len(), 2);
    assert_eq!(fp1.prefix_sha256.len(), 64);
    assert!(fp1.prefix_bytes > 0);

    let empty = compute_prefix_fingerprint(&[]);
    assert_eq!(empty, compute_prefix_fingerprint(&[]));
    assert_eq!(empty.segment_count, 0);
    assert_eq!(empty.prefix_bytes, 0);
}

#[test]
fn canonicalize_segment_and_verify_integrity_errors() {
    let (att_a, att_b) = (mk_att("att-a", b"alpha"), mk_att("att-b", b"beta"));
    let seg_crlf = CanonicalSegment::new(
        "s1",
        SegmentKind::System,
        TrustTier::User,
        true,
        "line1\r\nline2\r\n",
        vec![att_b.clone(), att_a.clone()],
    );
    let seg_lf = CanonicalSegment::new(
        "s1",
        SegmentKind::System,
        TrustTier::User,
        true,
        "line1\nline2\n",
        vec![att_a, att_b],
    );
    let (c1, c2) = (
        canonicalize_segment(&seg_crlf),
        canonicalize_segment(&seg_lf),
    );
    assert_eq!(c1.content, "line1\nline2\n");
    assert_eq!(c1, c2);
    assert_eq!(verify_segment_integrity(&c1), Ok(()));
    assert_eq!(
        compute_prefix_fingerprint(&[c1]),
        compute_prefix_fingerprint(&[c2])
    );

    assert_eq!(
        verify_segment_integrity(&mk_seg("   ", "body", true)),
        Err(CacheError::EmptySegmentId)
    );

    let mut bad_digest = mk_seg("s2", "body", true);
    bad_digest.content_sha256 = sha256_hex(b"tampered");
    assert!(matches!(
        verify_segment_integrity(&bad_digest),
        Err(CacheError::ContentDigestMismatch { segment_id, .. }) if segment_id == "s2"
    ));

    let mut bad_att = mk_att("att-bad", b"x");
    bad_att.sha256 = "not-a-valid-sha256".to_string();
    let seg_bad_att = CanonicalSegment::new(
        "s3",
        SegmentKind::AttachmentContext,
        TrustTier::Tool,
        true,
        "ctx",
        vec![bad_att],
    );
    assert!(matches!(
        verify_segment_integrity(&seg_bad_att),
        Err(CacheError::InvalidAttachmentDigest { attachment_id, .. }) if attachment_id == "att-bad"
    ));
}

#[test]
fn prefix_fingerprint_resists_framing_collisions() {
    let a = [mk_seg("s1", "ab", true), mk_seg("s2", "c", true)];
    let b = [mk_seg("s1", "a", true), mk_seg("s2", "bc", true)];
    let (fp_a, fp_b) = (
        compute_prefix_fingerprint(&a),
        compute_prefix_fingerprint(&b),
    );
    assert_ne!(fp_a.prefix_sha256, fp_b.prefix_sha256);
    assert_ne!(fp_a.segment_digests, fp_b.segment_digests);
}

#[test]
fn plan_cache_breakpoints_capabilities_thresholds_and_tail_boundary() {
    let large = "x".repeat(400);
    let segs = [
        mk_seg("s0", "tiny", true),
        mk_seg("s1", &large, true),
        mk_seg("s2", &large, true),
        mk_seg("s3", &large, true),
    ];
    let policy = CacheBreakpointPolicy {
        max_breakpoints: 2,
        min_prefix_bytes: 16,
        chars_per_token_estimate: 4,
    };

    let disabled_caps = ProviderCapabilities {
        supports_prefix_cache: Some(false),
        ..Default::default()
    };
    let disabled =
        plan_cache_breakpoints(&segs, &policy, Some(&disabled_caps)).expect("disabled plan");
    assert!(disabled.caching_disabled_by_capability);
    assert!(disabled.breakpoints.is_empty());

    let caps = ProviderCapabilities {
        supports_prefix_cache: Some(true),
        min_cacheable_prefix_tokens: Some(100),
        ..Default::default()
    };
    let plan = plan_cache_breakpoints(&segs, &policy, Some(&caps)).expect("enabled plan");
    assert!(!plan.caching_disabled_by_capability);
    assert!(!plan.breakpoints.is_empty() && plan.breakpoints.len() <= 2);
    for bp in &plan.breakpoints {
        assert!(bp.estimated_tokens >= 100);
        assert!(bp.segment_index >= 1);
        assert_eq!(bp.covered_segments, bp.segment_index + 1);
        assert_eq!(bp.prefix_sha256.len(), 64);
    }

    let mixed = [
        mk_seg("c0", &large, true),
        mk_seg("c1", &large, true),
        mk_seg("dyn", &large, false),
        mk_seg("c2", &large, true),
    ];
    let mixed_plan = plan_cache_breakpoints(&mixed, &policy, Some(&caps)).expect("mixed plan");
    assert_eq!(mixed_plan.stable_prefix_segments, 2);
    assert_eq!(
        mixed_plan.prefix_fingerprint,
        compute_prefix_fingerprint(&mixed[..2])
    );
    assert!(mixed_plan.breakpoints.iter().all(|bp| bp.segment_index < 2));

    let bad_policy = CacheBreakpointPolicy {
        max_breakpoints: 1,
        min_prefix_bytes: 16,
        chars_per_token_estimate: 0,
    };
    assert!(matches!(
        plan_cache_breakpoints(&segs, &bad_policy, Some(&caps)),
        Err(CacheError::InvalidBreakpointPolicy(_))
    ));
}

#[test]
fn diff_prefix_stability_covers_stable_and_all_eight_drift_reasons() {
    let base = [mk_seg("s0", "alpha", true), mk_seg("s1", "beta", true)];

    let stable = diff_prefix_stability(&base, &base);
    assert!(stable.is_stable);
    assert_eq!(stable.shared_prefix_segments, 2);
    assert_eq!(stable.first_drift_index, None);
    assert_eq!(stable.drift_reason, None);
    assert_eq!(stable.previous_prefix_sha256, stable.current_prefix_sha256);

    let trunc = diff_prefix_stability(&base, &base[..1]);
    assert!(!trunc.is_stable && trunc.first_drift_index == Some(1));
    assert_eq!(
        trunc.drift_reason,
        Some(DriftReason::PrefixTruncated {
            previous_len: 2,
            current_len: 1
        })
    );

    let added = diff_prefix_stability(&base[..1], &base);
    assert_eq!(added.first_drift_index, Some(1));
    assert_eq!(
        added.drift_reason,
        Some(DriftReason::SegmentAddedAtTail { index: 1 })
    );

    let id_diff = diff_prefix_stability(&base, &[base[0].clone(), mk_seg("s1-new", "beta", true)]);
    assert!(matches!(
        id_diff.drift_reason,
        Some(DriftReason::SegmentIdChanged { .. })
    ));

    let mut kind_seg = base[1].clone();
    kind_seg.kind = SegmentKind::Developer;
    assert!(matches!(
        diff_prefix_stability(&base, &[base[0].clone(), kind_seg]).drift_reason,
        Some(DriftReason::KindChanged { .. })
    ));

    let mut trust_seg = base[1].clone();
    trust_seg.trust_tier = TrustTier::Agent;
    assert!(matches!(
        diff_prefix_stability(&base, &[base[0].clone(), trust_seg]).drift_reason,
        Some(DriftReason::TrustTierChanged { .. })
    ));

    let mut cache_seg = base[1].clone();
    cache_seg.cacheable = false;
    assert!(matches!(
        diff_prefix_stability(&base, &[base[0].clone(), cache_seg]).drift_reason,
        Some(DriftReason::CacheableChanged { .. })
    ));

    let content_diff =
        diff_prefix_stability(&base, &[base[0].clone(), mk_seg("s1", "mutated", true)]);
    assert!(matches!(
        content_diff.drift_reason,
        Some(DriftReason::ContentMutated { .. })
    ));

    let mut att_seg = base[1].clone();
    att_seg.attachments.push(mk_att("a1", b"extra"));
    assert_eq!(
        diff_prefix_stability(&base, &[base[0].clone(), att_seg]).drift_reason,
        Some(DriftReason::AttachmentsChanged)
    );
}

#[test]
fn verify_watermark_continuity_pass_and_errors() {
    let prefix = [mk_seg("s0", "sys", true), mk_seg("s1", "dev", true)];
    let fp = compute_prefix_fingerprint(&prefix);
    let watermark = ConfirmedWatermark {
        turn_index: 3,
        prefix_sha256: fp.prefix_sha256.clone(),
        confirmed_segment_count: 2,
    };
    let exact = verify_watermark_continuity(&watermark, &prefix).expect("exact match");
    assert_eq!(exact.prefix_sha256, fp.prefix_sha256);
    let extended = [
        prefix[0].clone(),
        prefix[1].clone(),
        mk_seg("s2", "tail", false),
    ];
    assert!(verify_watermark_continuity(&watermark, &extended).is_ok());
    assert!(matches!(
        verify_watermark_continuity(&watermark, &prefix[..1]),
        Err(CacheError::WatermarkContinuityMismatch { turn_index: 3, .. })
    ));
    let mutated = [prefix[0].clone(), mk_seg("s1", "changed", true)];
    assert!(matches!(
        verify_watermark_continuity(&watermark, &mutated),
        Err(CacheError::WatermarkContinuityMismatch { turn_index: 3, .. })
    ));
}

#[test]
fn segment_digest_hashes_optional_tool_metadata_with_domain_separation() {
    use axon_protocol::ToolCallMeta;

    let base = mk_seg("s-tool", "output", true);
    let base_fp = compute_prefix_fingerprint(std::slice::from_ref(&base));

    let with_calls = base.clone().with_tool_calls(vec![ToolCallMeta {
        call_id: "call-1".to_string(),
        tool_name: "read_file".to_string(),
        arguments_json: "{\"path\":\"Cargo.toml\"}".to_string(),
    }]);
    let with_output = base.clone().with_tool_output_meta("call-1", "read_file");

    let mut only_call_id = base.clone();
    only_call_id.tool_call_id = Some("call-1".to_string());

    let mut only_tool_name = base.clone();
    only_tool_name.tool_name = Some("call-1".to_string());

    let fp_calls = compute_prefix_fingerprint(&[with_calls]);
    let fp_output = compute_prefix_fingerprint(&[with_output]);
    let fp_id = compute_prefix_fingerprint(&[only_call_id]);
    let fp_name = compute_prefix_fingerprint(&[only_tool_name]);

    assert_ne!(base_fp.prefix_sha256, fp_calls.prefix_sha256);
    assert_ne!(base_fp.prefix_sha256, fp_output.prefix_sha256);
    assert_ne!(fp_id.prefix_sha256, fp_name.prefix_sha256);
    assert_ne!(fp_output.prefix_sha256, fp_id.prefix_sha256);
}
