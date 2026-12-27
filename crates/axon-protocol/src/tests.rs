use super::*;
use serde_json::json;
use uuid::Uuid;

#[test]
fn protocol_version_parse_display_and_serde_string() {
    let current = ProtocolVersion::parse(PROTOCOL_VERSION).expect("valid PROTOCOL_VERSION");
    assert_eq!(current, ProtocolVersion::CURRENT);
    assert_eq!(current.to_string(), "1.0.0");

    let serialized = serde_json::to_string(&current).expect("serialize version");
    assert_eq!(serialized, "\"1.0.0\"");

    let deserialized: ProtocolVersion =
        serde_json::from_str(&serialized).expect("deserialize version");
    assert_eq!(deserialized, current);

    let parsed_from_str: ProtocolVersion = "2.14.9".parse().expect("FromStr parse");
    assert_eq!(parsed_from_str, ProtocolVersion::new(2, 14, 9));

    for invalid in [
        "",
        "1",
        "1.0",
        "1.0.0.0",
        "1.0.0-alpha",
        "v1.0.0",
        "1. 0.0",
        "-1.0.0",
        "1.+2.0",
    ] {
        let err = ProtocolVersion::parse(invalid).expect_err("must reject invalid semver");
        assert!(matches!(err, ProtocolError::InvalidProtocolVersion { .. }));
        assert!(serde_json::from_str::<ProtocolVersion>(&format!("\"{invalid}\"")).is_err());
    }
}

#[test]
fn protocol_version_negotiation_edge_cases() {
    let v1_0_0 = ProtocolVersion::new(1, 0, 0);
    let v1_0_5 = ProtocolVersion::new(1, 0, 5);
    let v1_2_3 = ProtocolVersion::new(1, 2, 3);
    let v1_4_1 = ProtocolVersion::new(1, 4, 1);
    let v2_0_0 = ProtocolVersion::new(2, 0, 0);

    // Exact match
    assert_eq!(ProtocolVersion::negotiate(v1_0_0, v1_0_0), Ok(v1_0_0));

    // Same minor: picks lower patch
    assert_eq!(ProtocolVersion::negotiate(v1_0_5, v1_0_0), Ok(v1_0_0));
    assert_eq!(ProtocolVersion::negotiate(v1_0_0, v1_0_5), Ok(v1_0_0));

    // Different minor: picks lower minor AND that peer's patch (not min of both patches)
    assert_eq!(ProtocolVersion::negotiate(v1_2_3, v1_4_1), Ok(v1_2_3));
    assert_eq!(ProtocolVersion::negotiate(v1_4_1, v1_2_3), Ok(v1_2_3));

    // Major mismatch: fails with IncompatibleMajorVersion
    assert_eq!(
        ProtocolVersion::negotiate(v1_4_1, v2_0_0),
        Err(ProtocolError::IncompatibleMajorVersion {
            client: v1_4_1,
            server: v2_0_0,
        })
    );
    assert_eq!(
        ProtocolVersion::negotiate(v2_0_0, v1_0_0),
        Err(ProtocolError::IncompatibleMajorVersion {
            client: v2_0_0,
            server: v1_0_0,
        })
    );
}

#[test]
fn trust_tier_total_ordering() {
    assert!(TrustTier::Agent < TrustTier::Tool);
    assert!(TrustTier::Tool < TrustTier::User);
    assert!(TrustTier::Agent < TrustTier::User);
    assert!(TrustTier::User > TrustTier::Tool);
    assert!(TrustTier::Tool > TrustTier::Agent);

    let mut tiers = [TrustTier::User, TrustTier::Agent, TrustTier::Tool];
    tiers.sort();
    assert_eq!(tiers, [TrustTier::Agent, TrustTier::Tool, TrustTier::User]);
}

#[test]
fn forbidden_legacy_identifier_rejection() {
    let forbidden = [
        "FastCtx",
        "fastctx",
        "FASTCTX",
        "fast_ctx",
        "Fast-Ctx",
        "legacy_fastctx_adapter",
        "background",
        "BACKGROUND",
        "ops_job_",
        "ops_job_start",
        "ops_job_status",
        "ops_job_cancel",
        "OPS_JOB_RUN",
    ];

    for name in forbidden {
        let err = validate_tool_identifier(name)
            .expect_err(&format!("must reject forbidden identifier '{name}'"));
        assert!(
            matches!(err, ProtocolError::ForbiddenLegacyIdentifier { .. }),
            "unexpected error for '{name}': {err:?}"
        );
    }

    assert!(matches!(
        validate_tool_identifier("   "),
        Err(ProtocolError::InvalidIdentifier { .. })
    ));

    for allowed in [
        "read_file",
        "search_workspace",
        "git_status",
        "ops_adapter_exec",
        "background_health_check",
    ] {
        assert_eq!(validate_tool_identifier(allowed), Ok(()));
    }

    let bad_schema = ToolSchema {
        name: "ops_job_start".to_string(),
        description: "forbidden".to_string(),
        access_mode: ToolAccessMode::Mutating,
        input_schema: json!({"type": "object"}),
        idempotent: false,
    };
    assert!(matches!(
        bad_schema.validate(),
        Err(ProtocolError::ForbiddenLegacyIdentifier { .. })
    ));

    let bad_call = ToolCallRequest {
        call_id: "call_1".to_string(),
        tool_name: "FastCtx".to_string(),
        arguments: json!({}),
        access_mode: ToolAccessMode::ReadOnly,
        timeout_ms: None,
    };
    assert!(matches!(
        bad_call.validate(),
        Err(ProtocolError::ForbiddenLegacyIdentifier { .. })
    ));
}

#[test]
fn provider_capabilities_exact_six_probe_fields_and_unknown_vs_unsupported() {
    let caps = ProviderCapabilities {
        supports_prefix_cache: Some(true),
        cache_ttl_secs: Some(300),
        min_cacheable_prefix_tokens: Some(1024),
        requires_request_affinity: None,
        supports_cached_usage_receipt: Some(false),
        invalidates_on_model_switch: Some(true),
        probe_evidence: vec![
            ProbeObservation::bool_probe(
                "supports_prefix_cache",
                true,
                UsageProvenance::RealProviderReceipt,
            ),
            ProbeObservation::u64_probe(
                "cache_ttl_secs",
                300,
                UsageProvenance::RealProviderReceipt,
            ),
            ProbeObservation::unknown(
                "requires_request_affinity",
                UsageProvenance::EstimatedUnavailable,
            ),
            ProbeObservation::bool_probe(
                "supports_cached_usage_receipt",
                false,
                UsageProvenance::SimulatedMockServer,
            ),
        ],
    };

    // Distinguish unknown (None) from verified unsupported (Some(false))
    assert_eq!(caps.requires_request_affinity, None);
    assert_eq!(caps.supports_cached_usage_receipt, Some(false));
    assert!(caps.probe_evidence[2].is_unknown());
    assert!(!caps.probe_evidence[2].is_verified_unsupported());
    assert!(!caps.probe_evidence[3].is_unknown());
    assert!(caps.probe_evidence[3].is_verified_unsupported());

    let value = serde_json::to_value(&caps).expect("serialize capabilities");
    let obj = value.as_object().expect("JSON object");
    for field in ProviderCapabilities::PROBE_FIELD_NAMES {
        assert!(
            obj.contains_key(field),
            "missing expected probe field '{field}' in serialized ProviderCapabilities"
        );
    }
    assert!(obj.contains_key("probe_evidence"));
    assert_eq!(obj.len(), 7);
    assert_eq!(obj.get("requires_request_affinity"), Some(&json!(null)));
    assert_eq!(
        obj.get("supports_cached_usage_receipt"),
        Some(&json!(false))
    );

    let round_tripped: ProviderCapabilities =
        serde_json::from_value(value).expect("deserialize capabilities");
    assert_eq!(round_tripped, caps);
}

#[test]
fn core_types_and_prompt_plan_serde_round_trip() {
    let watermark = ConfirmedWatermark {
        turn_index: 4,
        prefix_sha256: sha256_hex(b"prefix"),
        confirmed_segment_count: 2,
    };
    let wm_json = serde_json::to_string(&watermark).expect("serialize watermark");
    assert_eq!(
        serde_json::from_str::<ConfirmedWatermark>(&wm_json).expect("deserialize watermark"),
        watermark
    );

    let fragment = AttributedFragment {
        id: "frag-1".to_string(),
        kind: SegmentKind::MemoryRecall,
        trust_tier: TrustTier::Agent,
        source: "axon-memory".to_string(),
        content: "recalled summary".to_string(),
        token_estimate: Some(12),
        attachments: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        tool_name: None,
    };
    let frag_json = serde_json::to_string(&fragment).expect("serialize fragment");
    assert!(!frag_json.contains("attachments"));
    assert!(!frag_json.contains("tool_calls"));
    assert!(!frag_json.contains("tool_call_id"));
    assert!(!frag_json.contains("tool_name"));
    assert_eq!(
        serde_json::from_str::<AttributedFragment>(&frag_json).expect("deserialize fragment"),
        fragment
    );

    let attachment = AttachmentRef {
        id: "att-1".to_string(),
        media_type: "text/plain".to_string(),
        sha256: sha256_hex(b"hello attachment"),
        byte_len: 16,
        uri: "cas://sha256/att-1".to_string(),
        trust_tier: TrustTier::Tool,
        label: Some("diff.patch".to_string()),
    };

    let segment = CanonicalSegment::new(
        "seg-1",
        SegmentKind::System,
        TrustTier::User,
        true,
        "system prompt",
        vec![attachment],
    );
    assert_eq!(segment.content_sha256.len(), 64);

    let tool = ToolSchema {
        name: "read_file".to_string(),
        description: "Read file contents".to_string(),
        access_mode: ToolAccessMode::ReadOnly,
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        idempotent: true,
    };
    assert_eq!(tool.validate(), Ok(()));

    let plan = PromptPlan {
        plan_id: Uuid::new_v4(),
        session_id: "sess-42".to_string(),
        session_mode: SessionMode::WarmSession,
        model_id: "gpt-test".to_string(),
        provider_id: "openai-compatible".to_string(),
        stable_prefix_segments: vec![segment],
        dynamic_suffix_segments: vec![CanonicalSegment::new(
            "seg-2",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "hello",
            vec![],
        )],
        active_tools: vec![tool],
        prefix_bytes: 13,
        prefix_sha256: sha256_hex(b"system prompt"),
        plan_fingerprint: sha256_hex(b"plan-fp"),
        compile_duration_us: 420,
        reused_from_plan_id: Some(Uuid::new_v4()),
    };
    assert_eq!(plan.validate_tools(), Ok(()));

    let plan_json = serde_json::to_string(&plan).expect("serialize PromptPlan");
    let plan_rt: PromptPlan = serde_json::from_str(&plan_json).expect("deserialize PromptPlan");
    assert_eq!(plan_rt, plan);

    let decisions = [
        ExecDecision::Allow {
            reason: "read-only tool".to_string(),
        },
        ExecDecision::PromptUser {
            reason: "mutating tool".to_string(),
            summary: "Write file foo.rs".to_string(),
        },
        ExecDecision::Deny {
            reason: "blocked by policy".to_string(),
        },
    ];
    for decision in decisions {
        let s = serde_json::to_string(&decision).expect("serialize ExecDecision");
        let rt: ExecDecision = serde_json::from_str(&s).expect("deserialize ExecDecision");
        assert_eq!(rt, decision);
    }

    let tool_result = ToolCallResult {
        call_id: "call-1".to_string(),
        tool_name: "read_file".to_string(),
        ok: true,
        output: json!({"lines": 10}),
        error: None,
        duration_ms: Some(15),
    };
    let tr_json = serde_json::to_string(&tool_result).expect("serialize ToolCallResult");
    assert_eq!(
        serde_json::from_str::<ToolCallResult>(&tr_json).expect("deserialize ToolCallResult"),
        tool_result
    );
}

#[test]
fn gateway_request_response_and_stream_event_round_trips() {
    let req_id = Uuid::new_v4();
    let plan = PromptPlan {
        plan_id: Uuid::new_v4(),
        session_id: "sess-gw".to_string(),
        session_mode: SessionMode::ColdStart,
        model_id: "model-x".to_string(),
        provider_id: "provider-y".to_string(),
        stable_prefix_segments: vec![],
        dynamic_suffix_segments: vec![],
        active_tools: vec![],
        prefix_bytes: 0,
        prefix_sha256: sha256_hex(b""),
        plan_fingerprint: sha256_hex(b"empty"),
        compile_duration_us: 10,
        reused_from_plan_id: None,
    };

    let request = GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: req_id,
        model: "model-x".to_string(),
        plan,
        stream: true,
        max_output_tokens: Some(512),
        temperature: Some(0.25),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    };
    let req_json = serde_json::to_string(&request).expect("serialize GatewayRequest");
    assert!(req_json.contains("\"protocol_version\":\"1.0.0\""));
    let req_rt: GatewayRequest =
        serde_json::from_str(&req_json).expect("deserialize GatewayRequest");
    assert_eq!(req_rt, request);

    let tool_call = ToolCallRequest {
        call_id: "call-9".to_string(),
        tool_name: "read_file".to_string(),
        arguments: json!({"path": "Cargo.toml"}),
        access_mode: ToolAccessMode::ReadOnly,
        timeout_ms: Some(5_000),
    };

    let receipt = ProviderUsageReceipt {
        total_input_tokens: Some(1200),
        cached_input_tokens: Some(900),
        uncached_input_tokens: Some(300),
        cache_creation_input_tokens: None,
        output_tokens: Some(150),
        provenance: UsageProvenance::RealProviderReceipt,
        raw_source: Some("{\"usage\":{\"prompt_tokens\":1200}}".to_string()),
    };

    let response = GatewayResponse {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: req_id,
        model: "model-x".to_string(),
        output_text: "done".to_string(),
        reasoning_content: Some("checked Cargo.toml first".to_string()),
        tool_calls: vec![tool_call.clone()],
        usage: receipt.clone(),
        finish_reason: Some("stop".to_string()),
    };
    let resp_json = serde_json::to_string(&response).expect("serialize GatewayResponse");
    let resp_rt: GatewayResponse =
        serde_json::from_str(&resp_json).expect("deserialize GatewayResponse");
    assert_eq!(resp_rt, response);

    let tool_meta = ToolCallMeta::from_request(&tool_call);
    assert_eq!(tool_meta.call_id, "call-9");
    assert_eq!(tool_meta.tool_name, "read_file");
    assert_eq!(tool_meta.arguments_json, "{\"path\":\"Cargo.toml\"}");

    let seg_with_calls = CanonicalSegment::new(
        "asst-1",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        false,
        "",
        vec![],
    )
    .with_tool_calls(vec![tool_meta.clone()]);
    assert_eq!(seg_with_calls.tool_calls, vec![tool_meta]);

    let seg_with_output = CanonicalSegment::new(
        "tool-1",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        false,
        "ok",
        vec![],
    )
    .with_tool_output_meta("call-9", "read_file");
    assert_eq!(seg_with_output.tool_call_id.as_deref(), Some("call-9"));
    assert_eq!(seg_with_output.tool_name.as_deref(), Some("read_file"));

    let events = [
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 0,
            payload: GatewayStreamPayload::TextDelta {
                delta: "Hel".to_string(),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 1,
            payload: GatewayStreamPayload::ReasoningDelta {
                delta: "thinking...".to_string(),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 2,
            payload: GatewayStreamPayload::ToolCallDelta {
                call_id: "call-9".to_string(),
                tool_name: "read_file".to_string(),
                arguments_delta: "{\"path\":".to_string(),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 3,
            payload: GatewayStreamPayload::ToolCallReady { request: tool_call },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 4,
            payload: GatewayStreamPayload::Usage { receipt },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 5,
            payload: GatewayStreamPayload::Completed {
                finish_reason: Some("stop".to_string()),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 6,
            payload: GatewayStreamPayload::Error {
                code: "rate_limited".to_string(),
                message: "retry later".to_string(),
            },
        },
    ];

    for event in events {
        let ev_json = serde_json::to_string(&event).expect("serialize GatewayStreamEvent");
        let ev_rt: GatewayStreamEvent =
            serde_json::from_str(&ev_json).expect("deserialize GatewayStreamEvent");
        assert_eq!(ev_rt, event);
    }
}

#[test]
fn context_window_budget_split_clamping_clearing_and_semantics() {
    let default_budget = ContextWindowBudget::default();
    assert_eq!(default_budget.reported_context_window_tokens, None);
    assert_eq!(default_budget.context_window_tokens, None);
    assert_eq!(default_budget.default_context_window_tokens, 128_000);
    assert_eq!(
        default_budget.semantics,
        ContextWindowSemantics::Independent
    );
    assert_eq!(default_budget.effective_window_tokens(), 128_000);

    let mut budget = ContextWindowBudget::new(64_000);
    assert_eq!(budget.effective_window_tokens(), 64_000);

    // Provider reports 200_000; effective switches to reported.
    budget.set_reported_context_window(Some(200_000));
    assert_eq!(budget.reported_context_window_tokens, Some(200_000));
    assert_eq!(budget.effective_window_tokens(), 200_000);

    // User sets working cap below reported -> clamped to user cap.
    budget.set_user_context_window(Some(100_000));
    assert_eq!(budget.context_window_tokens, Some(100_000));
    assert_eq!(budget.effective_window_tokens(), 100_000);

    // User sets working cap above reported -> clamped to reported.
    budget.set_user_context_window(Some(300_000));
    assert_eq!(budget.effective_window_tokens(), 200_000);

    // Clearing user cap with Some(0) restores reported window.
    budget.set_user_context_window(Some(0));
    assert_eq!(budget.context_window_tokens, None);
    assert_eq!(budget.effective_window_tokens(), 200_000);

    // Clearing user cap with None restores reported window.
    budget.set_user_context_window(Some(50_000));
    assert_eq!(budget.effective_window_tokens(), 50_000);
    budget.set_user_context_window(None);
    assert_eq!(budget.context_window_tokens, None);
    assert_eq!(budget.effective_window_tokens(), 200_000);

    // Clearing reported with Some(0) or None restores default.
    budget.set_reported_context_window(Some(0));
    assert_eq!(budget.reported_context_window_tokens, None);
    assert_eq!(budget.effective_window_tokens(), 64_000);

    budget.set_reported_context_window(Some(150_000));
    budget.set_reported_context_window(None);
    assert_eq!(budget.effective_window_tokens(), 64_000);

    // Zero values stored directly (e.g., via deserialization) are treated as cleared.
    let zero_default = ContextWindowBudget {
        reported_context_window_tokens: Some(0),
        context_window_tokens: Some(0),
        default_context_window_tokens: 0,
        semantics: ContextWindowSemantics::Independent,
    };
    assert_eq!(zero_default.effective_window_tokens(), 1);

    // Independent vs Shared semantics.
    budget.set_reported_context_window(Some(100_000));
    budget.set_user_context_window(Some(80_000));
    budget.semantics = ContextWindowSemantics::Independent;
    assert_eq!(budget.effective_budget_for_usage(30_000), 80_000);

    budget.semantics = ContextWindowSemantics::Shared;
    assert_eq!(budget.effective_budget_for_usage(30_000), 50_000);
    assert_eq!(budget.effective_budget_for_usage(120_000), 0);

    let serialized = serde_json::to_string(&budget).expect("serialize ContextWindowBudget");
    assert!(serialized.contains("\"semantics\":\"shared\""));
    let deserialized: ContextWindowBudget =
        serde_json::from_str(&serialized).expect("deserialize ContextWindowBudget");
    assert_eq!(deserialized, budget);
}

#[test]
fn prefix_usage_calibration_headroom_and_field_invalidation() {
    let base_identity = PrefixCalibrationIdentity {
        generation: 1,
        prefix_sha256: sha256_hex(b"prefix-v1"),
        prefix_segment_count: 3,
        tools_sha256: sha256_hex(b"tools-v1"),
        media_sha256: sha256_hex(b"media-v1"),
        model_id: "claude-sonnet".to_string(),
        provider_id: "anthropic".to_string(),
    };

    let cal = PrefixUsageCalibration::new(base_identity.clone(), 101);
    assert_eq!(cal.headroom_pct, 10);
    // 101 + ceil(101 * 10 / 100) = 101 + 11 = 112
    assert_eq!(cal.calibrated_prefix_tokens(), 112);

    let exact_cal = PrefixUsageCalibration::new(base_identity.clone(), 100);
    assert_eq!(exact_cal.calibrated_prefix_tokens(), 110);

    let zero_cal = PrefixUsageCalibration::new(base_identity.clone(), 0);
    assert_eq!(zero_cal.calibrated_prefix_tokens(), 0);

    // Exact identity matches.
    assert!(cal.matches(&base_identity));

    // Mutating any single identity field must invalidate matches().
    let mut diff_generation = base_identity.clone();
    diff_generation.generation = 2;
    assert!(!cal.matches(&diff_generation));

    let mut diff_prefix_sha = base_identity.clone();
    diff_prefix_sha.prefix_sha256 = sha256_hex(b"prefix-v2");
    assert!(!cal.matches(&diff_prefix_sha));

    let mut diff_segment_count = base_identity.clone();
    diff_segment_count.prefix_segment_count = 4;
    assert!(!cal.matches(&diff_segment_count));

    let mut diff_tools_sha = base_identity.clone();
    diff_tools_sha.tools_sha256 = sha256_hex(b"tools-v2");
    assert!(!cal.matches(&diff_tools_sha));

    let mut diff_media_sha = base_identity.clone();
    diff_media_sha.media_sha256 = sha256_hex(b"media-v2");
    assert!(!cal.matches(&diff_media_sha));

    let mut diff_model = base_identity.clone();
    diff_model.model_id = "gpt-5".to_string();
    assert!(!cal.matches(&diff_model));

    let mut diff_provider = base_identity.clone();
    diff_provider.provider_id = "openai".to_string();
    assert!(!cal.matches(&diff_provider));

    // Serde defaults headroom_pct to 10 when omitted.
    let minimal_json = json!({
        "identity": base_identity,
        "settled_input_tokens": 101
    });
    let deserialized: PrefixUsageCalibration =
        serde_json::from_value(minimal_json).expect("deserialize PrefixUsageCalibration");
    assert_eq!(deserialized, cal);
}

#[test]
fn attachment_ref_is_image_and_dehydration_serde_round_trips() {
    let make_attachment = |media_type: &str| AttachmentRef {
        id: "att-img".to_string(),
        media_type: media_type.to_string(),
        sha256: sha256_hex(b"img-bytes"),
        byte_len: 4096,
        uri: "cas://sha256/att-img".to_string(),
        trust_tier: TrustTier::User,
        label: Some("screenshot.png".to_string()),
    };

    for image_type in ["image/png", "IMAGE/JPEG", "  Image/WebP  ", "image/svg+xml"] {
        assert!(
            make_attachment(image_type).is_image(),
            "expected '{image_type}' to be classified as image"
        );
    }

    for non_image_type in [
        "text/plain",
        "application/pdf",
        "application/image",
        "image",
        "",
    ] {
        assert!(
            !make_attachment(non_image_type).is_image(),
            "expected '{non_image_type}' not to be classified as image"
        );
    }

    // AttributedFragment defaults attachments to empty when omitted from JSON.
    let omitted_attachments_json = json!({
        "id": "frag-legacy",
        "kind": "user_message",
        "trust_tier": "user",
        "source": "cli",
        "content": "hello"
    });
    let legacy_frag: AttributedFragment =
        serde_json::from_value(omitted_attachments_json).expect("deserialize legacy fragment");
    assert!(legacy_frag.attachments.is_empty());

    // AttributedFragment with attachments round-trips cleanly.
    let img_attachment = make_attachment("image/png");
    let frag_with_att = AttributedFragment {
        id: "frag-img".to_string(),
        kind: SegmentKind::UserMessage,
        trust_tier: TrustTier::User,
        source: "cli".to_string(),
        content: "inspect this screenshot".to_string(),
        token_estimate: Some(256),
        attachments: vec![img_attachment.clone()],
        tool_calls: Vec::new(),
        tool_call_id: None,
        tool_name: None,
    };
    let frag_json = serde_json::to_string(&frag_with_att).expect("serialize fragment");
    assert!(frag_json.contains("\"attachments\""));
    let frag_rt: AttributedFragment =
        serde_json::from_str(&frag_json).expect("deserialize fragment");
    assert_eq!(frag_rt, frag_with_att);

    // DehydratedImageReceipt round-trip with and without label.
    let receipt_with_label = DehydratedImageReceipt {
        segment_id: "seg-9".to_string(),
        attachment_id: img_attachment.id.clone(),
        media_type: img_attachment.media_type.clone(),
        byte_len: img_attachment.byte_len,
        blob_sha256: img_attachment.sha256.clone(),
        uri: img_attachment.uri.clone(),
        label: img_attachment.label.clone(),
        estimated_tokens_saved: 1024,
    };
    let receipt_json =
        serde_json::to_string(&receipt_with_label).expect("serialize DehydratedImageReceipt");
    let receipt_rt: DehydratedImageReceipt =
        serde_json::from_str(&receipt_json).expect("deserialize DehydratedImageReceipt");
    assert_eq!(receipt_rt, receipt_with_label);

    let receipt_no_label = DehydratedImageReceipt {
        label: None,
        ..receipt_with_label
    };
    let receipt_no_label_json = serde_json::to_string(&receipt_no_label)
        .expect("serialize DehydratedImageReceipt without label");
    assert!(!receipt_no_label_json.contains("\"label\""));
    let receipt_no_label_rt: DehydratedImageReceipt = serde_json::from_str(&receipt_no_label_json)
        .expect("deserialize DehydratedImageReceipt without label");
    assert_eq!(receipt_no_label_rt, receipt_no_label);
}

#[test]
fn base64_encode_decode_roundtrip_and_invalid_rejection() {
    let cases: &[(&[u8], &str)] = &[
        (b"", ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
    ];
    for (raw, expected) in cases {
        let encoded = base64_encode(raw);
        assert_eq!(&encoded, expected);
        let decoded = base64_decode(&encoded).expect("decode valid base64");
        assert_eq!(decoded.as_slice(), *raw);
    }

    // Full byte spectrum 0..=255 round-trip.
    let all_bytes: Vec<u8> = (0u8..=255).collect();
    let enc = base64_encode(&all_bytes);
    let dec = base64_decode(&enc).expect("decode all bytes");
    assert_eq!(dec, all_bytes);

    // Invalid inputs must be rejected cleanly.
    for invalid in [
        "a", "ab", "abc", "====", "Zm=v", "Zm==Zm==", "Zm9$", "Zm9v\n",
        "Zh==", // non-canonical trailing bits (0x66 -> 0x67)
        "Zm9=", // non-canonical trailing bits
    ] {
        let err = base64_decode(invalid).expect_err(&format!("must reject '{invalid}'"));
        assert!(matches!(err, ProtocolError::InvalidBase64 { .. }));
    }
}

#[test]
fn attachment_ref_parse_inline_image_base64_and_debug_redaction() {
    let payload = b"\x89PNG\r\n\x1a\nhello";
    let b64 = base64_encode(payload);

    for mime in ["image/png", "image/jpeg", "image/webp"] {
        let att = AttachmentRef {
            id: "img-1".to_string(),
            media_type: mime.to_string(),
            sha256: sha256_hex(payload),
            byte_len: payload.len() as u64,
            uri: format!("data:{mime};base64,{b64}"),
            trust_tier: TrustTier::User,
            label: Some("img".to_string()),
        };
        assert_eq!(att.parse_inline_image_base64(), Some((mime, b64.as_str())));

        let debug_str = format!("{att:?}");
        assert!(
            !debug_str.contains(&b64),
            "Debug must redact base64 payload: {debug_str}"
        );
        assert!(
            debug_str.contains(&format!("data:{mime};base64,[REDACTED]")),
            "Debug must contain redacted data URI: {debug_str}"
        );
    }

    // Non-data URI is preserved in Debug.
    let cas_att = AttachmentRef {
        id: "cas-1".to_string(),
        media_type: "image/png".to_string(),
        sha256: sha256_hex(payload),
        byte_len: payload.len() as u64,
        uri: "cas://sha256/abc".to_string(),
        trust_tier: TrustTier::User,
        label: None,
    };
    assert_eq!(cas_att.parse_inline_image_base64(), None);
    assert!(format!("{cas_att:?}").contains("cas://sha256/abc"));

    // Unsupported MIME types rejected.
    for bad_mime in ["image/gif", "image/svg+xml", "text/plain"] {
        let att = AttachmentRef {
            uri: format!("data:{bad_mime};base64,{b64}"),
            ..cas_att.clone()
        };
        assert_eq!(att.parse_inline_image_base64(), None);
    }

    // Malformed base64 rejected.
    let bad_b64_att = AttachmentRef {
        uri: "data:image/png;base64,!!!notbase64!!!".to_string(),
        ..cas_att.clone()
    };
    assert_eq!(bad_b64_att.parse_inline_image_base64(), None);

    // Oversized (> MAX_INLINE_IMAGE_BYTES) rejected.
    let oversized = vec![0u8; MAX_INLINE_IMAGE_BYTES + 1];
    let oversized_b64 = base64_encode(&oversized);
    let oversized_att = AttachmentRef {
        uri: format!("data:image/png;base64,{oversized_b64}"),
        ..cas_att
    };
    assert_eq!(oversized_att.parse_inline_image_base64(), None);
}
