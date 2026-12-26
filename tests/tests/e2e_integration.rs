#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axon_budget::{BudgetLedger, BudgetLimits};
use axon_cache::{CacheBreakpointPolicy, plan_cache_breakpoints, verify_watermark_continuity};
use axon_client_context::{
    AttachmentStore, ContextAssemblyRequest, ContextError, ContextOrchestrator,
    InMemoryAttachmentStore,
};
use axon_client_tests::{MockProviderServer, MockServerState};
use axon_gateway::{GatewayClient, GatewayConfig, GatewayError, ProviderAuth};
use axon_live_cut::{CompactionRequest, LiveCutError, LiveCutPolicy, compact_prompt};
use axon_memory::{
    JsonlMemoryStore, MemoryEntry, MemoryProvenance, MemoryQuery, MemoryScope, MemoryStore,
};
use axon_observability::{JsonlTraceSink, RolloutAuditExport, TraceSink};
use axon_ops_adapter::{
    ExecutorPolicy, MockOpsProvider, OpsError, OpsJsonRpcRequest, OpsProviderRegistry,
    RuleBasedExecutorPolicy, reject_legacy_ops_api,
};
use axon_protocol::{
    AttributedFragment, CanonicalSegment, ConfirmedWatermark, ExecDecision, GatewayRequest,
    GatewayStreamEvent, GatewayStreamPayload, ProbeObservation, PromptPlan, ProtocolError,
    ProtocolVersion, ProviderCapabilities, ProviderUsageReceipt, SegmentKind, SessionMode,
    ToolAccessMode, ToolCallRequest, ToolSchema, TrustTier, UsageProvenance,
};
use axon_session::{RolloutEvent, SessionLedger};
use serde_json::json;
use tempfile::tempdir;
use uuid::Uuid;

fn mock_gateway_client(base_url: String) -> GatewayClient {
    GatewayClient::new(GatewayConfig {
        provider_id: "loopback-mock".to_string(),
        endpoint_url: base_url,
        default_model: "axon-test-model".to_string(),
        auth: ProviderAuth::None,
        timeout_ms: 5_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    })
    .expect("valid mock gateway config")
}

fn sample_tool_schema(name: &str, mode: ToolAccessMode) -> ToolSchema {
    ToolSchema {
        name: name.to_string(),
        description: format!("tool {name}"),
        access_mode: mode,
        input_schema: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } }
        }),
        idempotent: mode == ToolAccessMode::ReadOnly,
    }
}

fn make_fragment(
    id: &str,
    kind: SegmentKind,
    trust_tier: TrustTier,
    content: impl Into<String>,
) -> AttributedFragment {
    AttributedFragment {
        id: id.to_string(),
        kind,
        trust_tier,
        source: format!("test:{id}"),
        content: content.into(),
        token_estimate: None,
        tool_calls: Vec::new(),
        tool_call_id: None,
        tool_name: None,
        attachments: Vec::new(),
    }
}

fn make_gateway_request(plan: PromptPlan, stream: bool) -> GatewayRequest {
    GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: plan.model_id.clone(),
        plan,
        stream,
        max_output_tokens: Some(256),
        temperature: Some(0.0),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    }
}

#[tokio::test]
#[allow(deprecated)]
async fn cold_warm_resumed_session_full_pipeline() {
    let dir = tempdir().expect("tempdir");
    let ledger_path = dir.path().join("session.jsonl");
    let memory_path = dir.path().join("memory.jsonl");
    let trace_path = dir.path().join("trace.jsonl");

    let mut ledger = SessionLedger::create_new(
        &ledger_path,
        "sess-pipeline-1",
        ProtocolVersion::CURRENT,
        "axon-test-model",
        "loopback-mock",
        1_700_000_000_000,
    )
    .expect("create session ledger");
    assert_eq!(ledger.mode(), SessionMode::ColdStart);

    let mut memory = JsonlMemoryStore::open_or_create(&memory_path).expect("open memory store");
    let mem_entry = MemoryEntry::new(
        "mem-prefix-rule",
        "prompt-cache",
        MemoryScope::Project,
        "Always keep system and developer instructions immutable across turns.",
        MemoryProvenance {
            source: "architecture-note".to_string(),
            session_id: Some("sess-pipeline-1".to_string()),
            recorded_at_ms: 1_700_000_000_010,
            trust_tier: TrustTier::Tool,
            verified: true,
            tags: vec!["cache".to_string(), "prefix".to_string()],
        },
    )
    .expect("create memory entry");
    memory
        .write_entry(mem_entry, 1_700_000_000_010)
        .expect("write memory entry");

    let mut attachments = InMemoryAttachmentStore::new();
    let attachment_ref = attachments
        .put(
            "att-spec",
            "text/plain",
            "memory://att-spec",
            TrustTier::User,
            Some("spec.txt".to_string()),
            b"immutable protocol specification excerpt",
        )
        .expect("store attachment");

    let ops = MockOpsProvider::new("mock-ops-pipeline");
    ops.register_tool(
        sample_tool_schema("read_workspace_file", ToolAccessMode::ReadOnly),
        vec!["fs".to_string()],
        "workspace content",
    )
    .expect("register tool");

    let server = MockProviderServer::start(MockServerState {
        completion_text: "turn-1 acknowledged".to_string(),
        ..MockServerState::default()
    })
    .await;
    let client = mock_gateway_client(server.base_url());
    let orchestrator = ContextOrchestrator::default();

    let system_frag = make_fragment(
        "sys-0",
        SegmentKind::System,
        TrustTier::User,
        "You are Axon, a deterministic pure-Rust engineering assistant.",
    );
    let dev_frag = make_fragment(
        "dev-0",
        SegmentKind::Developer,
        TrustTier::User,
        "Preserve stable prefix segments and never fabricate billing provenance.",
    );

    let req1 = ContextAssemblyRequest {
        session_id: "sess-pipeline-1".to_string(),
        session_mode: ledger.mode(),
        model_id: "axon-test-model".to_string(),
        provider_id: "loopback-mock".to_string(),
        turn_index: 1,
        fragments: vec![
            system_frag.clone(),
            dev_frag.clone(),
            make_fragment(
                "user-1",
                SegmentKind::UserMessage,
                TrustTier::User,
                "Summarize the prompt-cache invariant.",
            ),
        ],
        attachments: vec![attachment_ref],
        requested_tool_names: vec!["read_workspace_file".to_string()],
        result_handles: Vec::new(),
        memory_query: Some(MemoryQuery {
            query: "prefix cache".to_string(),
            scope: Some(MemoryScope::Project),
            tags: vec!["cache".to_string()],
            min_trust: None,
            include_superseded: false,
            limit: 4,
            max_total_bytes: Some(2048),
        }),
        confirmed_watermark: ledger.confirmed_watermark().cloned(),
        capabilities: None,
        previous_plan_id: None,
        prefix_calibration: None,
        calibration_generation: 0,
        window_budget: None,
        shared_peer_tokens: 0,
        checkpoint_dehydrate: false,
    };

    let outcome1 = orchestrator
        .assemble(&req1, &attachments, &ops, Some(&memory), None)
        .expect("turn 1 assembly");
    assert_eq!(outcome1.recalled_memory_ids, vec!["mem-prefix-rule"]);
    assert_eq!(outcome1.loaded_tool_schemas.len(), 1);
    assert_eq!(outcome1.verified_attachments.len(), 1);
    assert_eq!(outcome1.plan.stable_prefix_segments.len(), 2);

    let mut budget = BudgetLedger::new(BudgetLimits::default()).expect("budget ledger");
    let mut trace =
        JsonlTraceSink::create_new(&trace_path, "sess-pipeline-1").expect("create trace sink");

    let gw_req1 = make_gateway_request(outcome1.plan.clone(), false);
    let gw_resp1 = client
        .send_request_tracked(
            &gw_req1,
            Some(&mut budget),
            Some(&mut trace),
            1_700_000_000_100,
        )
        .await
        .expect("turn 1 gateway request");
    assert_eq!(gw_resp1.output_text, "turn-1 acknowledged");
    assert_eq!(
        gw_resp1.usage.provenance,
        UsageProvenance::SimulatedMockServer
    );

    let watermark = ConfirmedWatermark {
        turn_index: 1,
        prefix_sha256: outcome1.plan.prefix_sha256.clone(),
        confirmed_segment_count: outcome1.plan.stable_prefix_segments.len(),
    };
    ledger
        .append_event(
            1_700_000_000_110,
            RolloutEvent::TurnAppended {
                turn_index: 1,
                segments: outcome1.plan.stable_prefix_segments.clone(),
            },
        )
        .expect("append turn");
    ledger
        .append_event(
            1_700_000_000_120,
            RolloutEvent::UsageRecorded {
                turn_index: 1,
                receipt: gw_resp1.usage.clone(),
            },
        )
        .expect("append usage");
    ledger
        .append_event(
            1_700_000_000_130,
            RolloutEvent::WatermarkConfirmed {
                watermark: watermark.clone(),
            },
        )
        .expect("append watermark");
    assert_eq!(ledger.mode(), SessionMode::WarmSession);

    let replayed = SessionLedger::open_replay(&ledger_path).expect("replay session ledger");
    assert_eq!(replayed.mode(), SessionMode::ResumedSession);
    assert_eq!(replayed.confirmed_watermark(), Some(&watermark));

    let req2 = ContextAssemblyRequest {
        session_id: replayed.snapshot().session_id.clone(),
        session_mode: replayed.mode(),
        model_id: replayed.snapshot().model_id.clone(),
        provider_id: replayed.snapshot().provider_id.clone(),
        turn_index: 2,
        fragments: vec![
            system_frag,
            dev_frag,
            make_fragment(
                "user-1",
                SegmentKind::UserMessage,
                TrustTier::User,
                "Summarize the prompt-cache invariant.",
            ),
            make_fragment(
                "asst-1",
                SegmentKind::AssistantMessage,
                TrustTier::Agent,
                gw_resp1.output_text,
            ),
            make_fragment(
                "user-2",
                SegmentKind::UserMessage,
                TrustTier::User,
                "Now confirm prefix continuity on the resumed turn.",
            ),
        ],
        attachments: Vec::new(),
        requested_tool_names: vec!["read_workspace_file".to_string()],
        result_handles: Vec::new(),
        memory_query: None,
        confirmed_watermark: replayed.confirmed_watermark().cloned(),
        capabilities: None,
        previous_plan_id: Some(outcome1.plan.plan_id),
        prefix_calibration: None,
        calibration_generation: 0,
        window_budget: None,
        shared_peer_tokens: 0,
        checkpoint_dehydrate: false,
    };

    let outcome2 = orchestrator
        .assemble(&req2, &attachments, &ops, Some(&memory), Some(&budget))
        .expect("turn 2 assembly");
    assert_eq!(outcome2.plan.session_mode, SessionMode::ResumedSession);
    assert_eq!(outcome2.plan.prefix_sha256, outcome1.plan.prefix_sha256);
    assert_eq!(
        outcome2.plan.reused_from_plan_id,
        Some(outcome1.plan.plan_id)
    );
    verify_watermark_continuity(&watermark, &outcome2.plan.stable_prefix_segments)
        .expect("confirmed prefix continuity across replay");
    assert_eq!(server.hit_count(), 1);
}

#[tokio::test]
#[allow(deprecated)]
async fn live_cut_compaction_preserves_confirmed_watermark_and_calls_gateway() {
    let server = MockProviderServer::start(MockServerState {
        completion_text: "compacted turn accepted".to_string(),
        ..MockServerState::default()
    })
    .await;
    let client = mock_gateway_client(server.base_url());
    let attachments = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::new("mock-ops-live-cut");

    let orchestrator = ContextOrchestrator::new(
        LiveCutPolicy {
            trigger_total_tokens: 120,
            target_total_tokens: 80,
            preserve_recent_tail_segments: 2,
            chars_per_token_estimate: 4,
            max_summary_bytes: 512,
            preserve_confirmed_prefix: true,
            ..LiveCutPolicy::default()
        },
        CacheBreakpointPolicy::default(),
        1024,
    );

    let system_frag = make_fragment(
        "sys-locked",
        SegmentKind::System,
        TrustTier::User,
        "System policy prefix that must remain byte-for-byte identical.",
    );
    let dev_frag = make_fragment(
        "dev-locked",
        SegmentKind::Developer,
        TrustTier::User,
        "Developer contract prefix pinned by confirmed watermark.",
    );

    let baseline = orchestrator
        .assemble(
            &ContextAssemblyRequest {
                session_id: "sess-live-cut".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 1,
                fragments: vec![system_frag.clone(), dev_frag.clone()],
                attachments: Vec::new(),
                requested_tool_names: Vec::new(),
                result_handles: Vec::new(),
                memory_query: None,
                confirmed_watermark: None,
                capabilities: None,
                previous_plan_id: None,
                prefix_calibration: None,
                calibration_generation: 0,
                window_budget: None,
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            },
            &attachments,
            &ops,
            None,
            None,
        )
        .expect("baseline assembly");

    let watermark = ConfirmedWatermark {
        turn_index: 1,
        prefix_sha256: baseline.plan.prefix_sha256.clone(),
        confirmed_segment_count: baseline.plan.stable_prefix_segments.len(),
    };

    let oversized_a = "alpha-history-segment ".repeat(40);
    let oversized_b = "beta-history-segment ".repeat(40);
    let oversized_c = "gamma-history-segment ".repeat(40);

    let compacted = orchestrator
        .assemble(
            &ContextAssemblyRequest {
                session_id: "sess-live-cut".to_string(),
                session_mode: SessionMode::WarmSession,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 2,
                fragments: vec![
                    system_frag,
                    dev_frag,
                    make_fragment(
                        "mid-1",
                        SegmentKind::UserMessage,
                        TrustTier::User,
                        oversized_a,
                    ),
                    make_fragment(
                        "mid-2",
                        SegmentKind::AssistantMessage,
                        TrustTier::Agent,
                        oversized_b,
                    ),
                    make_fragment(
                        "mid-3",
                        SegmentKind::UserMessage,
                        TrustTier::User,
                        oversized_c,
                    ),
                    make_fragment(
                        "tail-1",
                        SegmentKind::AssistantMessage,
                        TrustTier::Agent,
                        "Recent assistant reply kept verbatim.",
                    ),
                    make_fragment(
                        "tail-2",
                        SegmentKind::UserMessage,
                        TrustTier::User,
                        "Latest user question kept verbatim.",
                    ),
                ],
                attachments: Vec::new(),
                requested_tool_names: Vec::new(),
                result_handles: Vec::new(),
                memory_query: None,
                confirmed_watermark: Some(watermark.clone()),
                capabilities: None,
                previous_plan_id: Some(baseline.plan.plan_id),
                prefix_calibration: None,
                calibration_generation: 0,
                window_budget: None,
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            },
            &attachments,
            &ops,
            None,
            None,
        )
        .expect("compacted assembly");

    assert!(compacted.compaction_report.triggered);
    assert!(compacted.compaction_report.folded_segment_count >= 3);
    assert!(compacted.compaction_report.prefix_preserved);
    assert_eq!(compacted.plan.prefix_sha256, watermark.prefix_sha256);
    assert_eq!(
        compacted.plan.stable_prefix_segments,
        baseline.plan.stable_prefix_segments
    );
    verify_watermark_continuity(&watermark, &compacted.plan.stable_prefix_segments)
        .expect("watermark prefix byte-for-byte continuity");

    let summary = compacted
        .summary_segment
        .as_ref()
        .expect("compaction summary segment");
    assert_eq!(summary.kind, SegmentKind::CompactedSummary);
    assert_eq!(summary.trust_tier, TrustTier::Agent);
    assert!(!summary.cacheable);

    let gw_resp = client
        .send_request(&make_gateway_request(compacted.plan, false))
        .await
        .expect("gateway completion after live-cut");
    assert_eq!(gw_resp.output_text, "compacted turn accepted");
    assert_eq!(server.hit_count(), 1);
}

#[tokio::test]
#[allow(deprecated)]
async fn streaming_sse_tool_call_ops_policy_batch_and_preview_reingestion() {
    let stream_req_id = Uuid::new_v4();
    let streamed_tool_call = ToolCallRequest {
        call_id: "call-read-log".to_string(),
        tool_name: "read_build_log".to_string(),
        arguments: json!({"path": "target/build.log"}),
        access_mode: ToolAccessMode::ReadOnly,
        timeout_ms: Some(1_000),
    };

    let stream_events = vec![
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: stream_req_id,
            sequence: 1,
            payload: GatewayStreamPayload::TextDelta {
                delta: "Checking build logs now.".to_string(),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: stream_req_id,
            sequence: 2,
            payload: GatewayStreamPayload::ToolCallReady {
                request: streamed_tool_call.clone(),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: stream_req_id,
            sequence: 3,
            payload: GatewayStreamPayload::Usage {
                receipt: ProviderUsageReceipt {
                    total_input_tokens: Some(90),
                    cached_input_tokens: Some(60),
                    uncached_input_tokens: Some(30),
                    cache_creation_input_tokens: None,
                    output_tokens: Some(18),
                    provenance: UsageProvenance::SimulatedMockServer,
                    raw_source: Some("loopback-mock-stream".to_string()),
                },
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: stream_req_id,
            sequence: 4,
            payload: GatewayStreamPayload::Completed {
                finish_reason: Some("tool_calls".to_string()),
            },
        },
    ];

    let server = MockProviderServer::start(MockServerState {
        stream_events,
        ..MockServerState::default()
    })
    .await;
    let client = mock_gateway_client(server.base_url());

    let large_log_output = format!("BUILD_LOG_HEADER::{}", "x".repeat(512));
    let mock_ops = Arc::new(MockOpsProvider::new("mock-ops-stream"));
    mock_ops
        .register_tool(
            sample_tool_schema("read_build_log", ToolAccessMode::ReadOnly),
            vec!["logs".to_string()],
            large_log_output.clone(),
        )
        .expect("register read_build_log");
    mock_ops
        .register_tool(
            sample_tool_schema("apply_workspace_patch", ToolAccessMode::Mutating),
            vec!["fs".to_string()],
            "patched",
        )
        .expect("register apply_workspace_patch");
    mock_ops
        .register_tool(
            sample_tool_schema("delete_all_files", ToolAccessMode::Mutating),
            vec!["danger".to_string()],
            "never runs",
        )
        .expect("register delete_all_files");

    let registry = OpsProviderRegistry::default();
    registry.register("mock-ops", mock_ops);
    registry.hot_swap("mock-ops").expect("hot swap to mock-ops");
    let active_ops = registry.active();

    let attachments = InMemoryAttachmentStore::new();
    let orchestrator = ContextOrchestrator::new(
        LiveCutPolicy::default(),
        CacheBreakpointPolicy::default(),
        96,
    );

    let turn1 = orchestrator
        .assemble(
            &ContextAssemblyRequest {
                session_id: "sess-stream-ops".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 1,
                fragments: vec![
                    make_fragment("sys-1", SegmentKind::System, TrustTier::User, "System."),
                    make_fragment(
                        "user-1",
                        SegmentKind::UserMessage,
                        TrustTier::User,
                        "Inspect build log.",
                    ),
                ],
                attachments: Vec::new(),
                requested_tool_names: vec!["read_build_log".to_string()],
                result_handles: Vec::new(),
                memory_query: None,
                confirmed_watermark: None,
                capabilities: None,
                previous_plan_id: None,
                prefix_calibration: None,
                calibration_generation: 0,
                window_budget: None,
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            },
            &attachments,
            active_ops.as_ref(),
            None,
            None,
        )
        .expect("turn 1 assembly");

    let events = client
        .send_stream(&make_gateway_request(turn1.plan, true))
        .await
        .expect("SSE stream");
    assert_eq!(events.len(), 4);
    assert!(matches!(
        &events[0].payload,
        GatewayStreamPayload::TextDelta { delta } if delta == "Checking build logs now."
    ));
    let ready_call = match &events[1].payload {
        GatewayStreamPayload::ToolCallReady { request } => request.clone(),
        other => panic!("expected ToolCallReady, got {other:?}"),
    };
    assert_eq!(ready_call, streamed_tool_call);
    assert!(matches!(
        &events[2].payload,
        GatewayStreamPayload::Usage { receipt }
            if receipt.provenance == UsageProvenance::SimulatedMockServer
    ));
    assert!(matches!(
        &events[3].payload,
        GatewayStreamPayload::Completed {
            finish_reason: Some(reason)
        } if reason == "tool_calls"
    ));

    let mut deny_tools = BTreeSet::new();
    deny_tools.insert("delete_all_files".to_string());
    let policy = RuleBasedExecutorPolicy {
        deny_tools,
        allow_tools: BTreeSet::new(),
        prompt_on_mutating: true,
        ..RuleBasedExecutorPolicy::default()
    };

    let mutating_call = ToolCallRequest {
        call_id: "call-patch".to_string(),
        tool_name: "apply_workspace_patch".to_string(),
        arguments: json!({"path": "src/lib.rs"}),
        access_mode: ToolAccessMode::Mutating,
        timeout_ms: None,
    };
    let denied_call = ToolCallRequest {
        call_id: "call-delete".to_string(),
        tool_name: "delete_all_files".to_string(),
        arguments: json!({"path": "/"}),
        access_mode: ToolAccessMode::Mutating,
        timeout_ms: None,
    };

    assert!(matches!(
        policy.evaluate(&ready_call),
        ExecDecision::Allow { .. }
    ));
    assert!(matches!(
        policy.evaluate(&mutating_call),
        ExecDecision::PromptUser { .. }
    ));
    assert!(matches!(
        policy.evaluate(&denied_call),
        ExecDecision::Deny { .. }
    ));

    let handle = active_ops
        .put(large_log_output.clone())
        .expect("offload ResultHandle");
    assert_eq!(handle.byte_len, large_log_output.len());

    let turn2 = orchestrator
        .assemble(
            &ContextAssemblyRequest {
                session_id: "sess-stream-ops".to_string(),
                session_mode: SessionMode::WarmSession,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 2,
                fragments: vec![
                    make_fragment("sys-1", SegmentKind::System, TrustTier::User, "System."),
                    make_fragment(
                        "user-2",
                        SegmentKind::UserMessage,
                        TrustTier::User,
                        "Summarize the offloaded build log preview.",
                    ),
                ],
                attachments: Vec::new(),
                requested_tool_names: Vec::new(),
                result_handles: vec![handle.clone()],
                memory_query: None,
                confirmed_watermark: None,
                capabilities: None,
                previous_plan_id: None,
                prefix_calibration: None,
                calibration_generation: 0,
                window_budget: None,
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            },
            &attachments,
            active_ops.as_ref(),
            None,
            None,
        )
        .expect("turn 2 assembly with offloaded preview");

    let preview_seg = turn2
        .plan
        .dynamic_suffix_segments
        .iter()
        .find(|seg| seg.segment_id == format!("result-preview-{}", handle.id))
        .expect("re-ingested tool output preview segment");
    assert_eq!(preview_seg.kind, SegmentKind::ToolOutput);
    assert_eq!(preview_seg.trust_tier, TrustTier::Tool);
    assert!(preview_seg.content.len() <= 96);
    assert!(preview_seg.content.starts_with("BUILD_LOG_HEADER::"));
}

#[tokio::test]
#[allow(deprecated)]
async fn provenance_honesty_end_to_end_audit_export() {
    let dir = tempdir().expect("tempdir");
    let trace_path = dir.path().join("audit-trace.jsonl");

    let server = MockProviderServer::start(MockServerState::default()).await;
    let client = mock_gateway_client(server.base_url());
    let attachments = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::new("mock-ops-audit");
    let orchestrator = ContextOrchestrator::default();

    let outcome = orchestrator
        .assemble(
            &ContextAssemblyRequest {
                session_id: "sess-audit-honesty".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 1,
                fragments: vec![
                    make_fragment("sys-1", SegmentKind::System, TrustTier::User, "Audit test."),
                    make_fragment("user-1", SegmentKind::UserMessage, TrustTier::User, "Ping."),
                ],
                attachments: Vec::new(),
                requested_tool_names: Vec::new(),
                result_handles: Vec::new(),
                memory_query: None,
                confirmed_watermark: None,
                capabilities: None,
                previous_plan_id: None,
                prefix_calibration: None,
                calibration_generation: 0,
                window_budget: None,
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            },
            &attachments,
            &ops,
            None,
            None,
        )
        .expect("assemble audit prompt");

    let mut budget = BudgetLedger::new(BudgetLimits::default()).expect("budget ledger");
    let mut sink =
        JsonlTraceSink::create_new(&trace_path, "sess-audit-honesty").expect("create trace sink");

    let resp = client
        .send_request_tracked(
            &make_gateway_request(outcome.plan, false),
            Some(&mut budget),
            Some(&mut sink),
            1_700_000_001_000,
        )
        .await
        .expect("tracked gateway request");
    assert_eq!(resp.usage.provenance, UsageProvenance::SimulatedMockServer);

    assert_eq!(budget.real_billed().receipt_count, 0);
    assert_eq!(budget.real_billed().total_tokens, None);
    let sim_budget = budget.bucket(UsageProvenance::SimulatedMockServer);
    assert_eq!(sim_budget.receipt_count, 1);
    assert_eq!(sim_budget.total_input_tokens, Some(120));
    assert_eq!(sim_budget.cached_input_tokens, Some(80));
    assert_eq!(sim_budget.uncached_input_tokens, Some(40));
    assert_eq!(sim_budget.output_tokens, Some(24));

    let replayed_sink = JsonlTraceSink::open_replay(&trace_path).expect("replay trace sink");
    let audit: RolloutAuditExport = replayed_sink
        .export_rollout_audit()
        .expect("export rollout audit");
    assert_eq!(audit.session_id, "sess-audit-honesty");
    assert_eq!(audit.provenance_audit.real_provider.receipt_count, 0);
    assert_eq!(audit.provenance_audit.simulated_mock.receipt_count, 1);
    assert_eq!(
        audit.provenance_audit.simulated_mock.total_input_tokens,
        Some(120)
    );
    assert_eq!(
        audit.provenance_audit.simulated_mock.cached_input_tokens,
        Some(80)
    );
    assert_eq!(
        audit.provenance_audit.simulated_mock.output_tokens,
        Some(24)
    );
    assert_eq!(
        audit.provenance_audit.estimated_unavailable.receipt_count,
        0
    );
    assert_eq!(audit.export_sha256.len(), 64);
}

#[tokio::test]
#[allow(deprecated)]
async fn capability_probe_distinguishes_unknown_vs_unsupported_for_cache_planner() {
    let caps = ProviderCapabilities {
        supports_prefix_cache: Some(false),
        cache_ttl_secs: None,
        min_cacheable_prefix_tokens: Some(1024),
        requires_request_affinity: None,
        supports_cached_usage_receipt: Some(false),
        invalidates_on_model_switch: None,
        probe_evidence: vec![
            ProbeObservation::bool_probe(
                "supports_prefix_cache",
                false,
                UsageProvenance::SimulatedMockServer,
            ),
            ProbeObservation::unknown(
                "requires_request_affinity",
                UsageProvenance::SimulatedMockServer,
            ),
        ],
    };

    let server = MockProviderServer::start(MockServerState {
        capabilities: caps,
        stream_events: Vec::new(),
        completion_text: String::new(),
        tool_calls: Vec::new(),
        hit_count: AtomicUsize::new(0),
    })
    .await;
    let client = mock_gateway_client(server.base_url());

    let probed = client
        .probe_capabilities("axon-test-model")
        .await
        .expect("probe capabilities");
    assert_eq!(probed.supports_prefix_cache, Some(false));
    assert_eq!(probed.requires_request_affinity, None);
    assert!(probed.probe_evidence[0].is_verified_unsupported());
    assert!(probed.probe_evidence[1].is_unknown());

    let segments = vec![
        CanonicalSegment::new(
            "sys-large",
            SegmentKind::System,
            TrustTier::User,
            true,
            "Stable cacheable system prefix content. ".repeat(32),
            Vec::new(),
        ),
        CanonicalSegment::new(
            "dev-large",
            SegmentKind::Developer,
            TrustTier::User,
            true,
            "Stable cacheable developer prefix content. ".repeat(32),
            Vec::new(),
        ),
    ];

    let bp_plan =
        plan_cache_breakpoints(&segments, &CacheBreakpointPolicy::default(), Some(&probed))
            .expect("plan cache breakpoints");
    assert!(bp_plan.caching_disabled_by_capability);
    assert!(bp_plan.breakpoints.is_empty());
    assert_eq!(server.hit_count(), 1);
}

#[tokio::test]
#[allow(deprecated)]
async fn cross_layer_security_legacy_rejection_and_no_memory_trust_promotion() {
    let dir = tempdir().expect("tempdir");
    let memory_path = dir.path().join("security-memory.jsonl");

    let server = MockProviderServer::start(MockServerState::default()).await;
    let client = mock_gateway_client(server.base_url());
    let attachments = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::new("mock-ops-security");
    let orchestrator = ContextOrchestrator::default();

    for forbidden in ["FastCtx", "background", "ops_job_start"] {
        // Layer 1: axon-ops-adapter
        assert!(matches!(
            reject_legacy_ops_api(forbidden),
            Err(OpsError::LegacyApiForbidden(_))
        ));
        assert!(matches!(
            ops.register_tool(
                sample_tool_schema(forbidden, ToolAccessMode::ReadOnly),
                Vec::new(),
                "blocked",
            ),
            Err(OpsError::LegacyApiForbidden(_))
        ));
        assert!(matches!(
            OpsJsonRpcRequest::new(json!(1), forbidden, json!({})),
            Err(OpsError::LegacyApiForbidden(_))
        ));

        // Layer 2: axon-client-context
        let ctx_err = orchestrator
            .assemble(
                &ContextAssemblyRequest {
                    session_id: "sess-security".to_string(),
                    session_mode: SessionMode::ColdStart,
                    model_id: "axon-test-model".to_string(),
                    provider_id: "loopback-mock".to_string(),
                    turn_index: 1,
                    fragments: vec![make_fragment(
                        "sys-1",
                        SegmentKind::System,
                        TrustTier::User,
                        "Security check.",
                    )],
                    attachments: Vec::new(),
                    requested_tool_names: vec![forbidden.to_string()],
                    result_handles: Vec::new(),
                    memory_query: None,
                    confirmed_watermark: None,
                    capabilities: None,
                    previous_plan_id: None,
                    prefix_calibration: None,
                    calibration_generation: 0,
                    window_budget: None,
                    shared_peer_tokens: 0,
                    checkpoint_dehydrate: false,
                },
                &attachments,
                &ops,
                None,
                None,
            )
            .expect_err("context orchestrator must reject legacy tool");
        assert!(matches!(
            ctx_err,
            ContextError::Ops(OpsError::LegacyApiForbidden(_))
        ));

        // Layer 3: axon-live-cut
        let live_cut_err = compact_prompt(
            &CompactionRequest {
                session_id: "sess-security".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 1,
                segments: vec![CanonicalSegment::new(
                    "sys-1",
                    SegmentKind::System,
                    TrustTier::User,
                    true,
                    "Security check.",
                    Vec::new(),
                )],
                active_tools: vec![sample_tool_schema(forbidden, ToolAccessMode::ReadOnly)],
                confirmed_watermark: None,
                capabilities: None,
                previous_plan_id: None,
                calibrated_tokens_override: None,
                dehydrate_on_checkpoint: false,
            },
            &LiveCutPolicy::default(),
            &CacheBreakpointPolicy::default(),
        )
        .expect_err("live-cut must reject legacy active_tools");
        assert!(matches!(
            live_cut_err,
            LiveCutError::Protocol(ProtocolError::ForbiddenLegacyIdentifier { .. })
        ));

        // Layer 4: axon-gateway (rejected before HTTP I/O)
        let bad_plan = PromptPlan {
            plan_id: Uuid::new_v4(),
            session_id: "sess-security".to_string(),
            session_mode: SessionMode::ColdStart,
            model_id: "axon-test-model".to_string(),
            provider_id: "loopback-mock".to_string(),
            stable_prefix_segments: vec![CanonicalSegment::new(
                "sys-1",
                SegmentKind::System,
                TrustTier::User,
                true,
                "Security check.",
                Vec::new(),
            )],
            dynamic_suffix_segments: Vec::new(),
            active_tools: vec![sample_tool_schema(forbidden, ToolAccessMode::ReadOnly)],
            prefix_bytes: 15,
            prefix_sha256: "0".repeat(64),
            plan_fingerprint: "0".repeat(64),
            compile_duration_us: 1,
            reused_from_plan_id: None,
        };
        let gw_err = client
            .send_request(&make_gateway_request(bad_plan, false))
            .await
            .expect_err("gateway must reject legacy tool before HTTP I/O");
        assert!(matches!(
            gw_err,
            GatewayError::Protocol(ProtocolError::ForbiddenLegacyIdentifier { .. })
        ));
    }
    assert_eq!(
        server.hit_count(),
        0,
        "gateway must reject legacy tools before performing HTTP I/O"
    );

    // Memory recall must preserve Agent and Tool trust tiers and never promote them to User.
    let mut memory = JsonlMemoryStore::open_or_create(&memory_path).expect("open memory store");
    memory
        .write_entry(
            MemoryEntry::new(
                "mem-agent-note",
                "security",
                MemoryScope::Project,
                "Agent-authored security reminder.",
                MemoryProvenance {
                    source: "agent-summary".to_string(),
                    session_id: Some("sess-security".to_string()),
                    recorded_at_ms: 1_700_000_002_000,
                    trust_tier: TrustTier::Agent,
                    verified: false,
                    tags: vec!["security".to_string()],
                },
            )
            .expect("agent memory entry"),
            1_700_000_002_000,
        )
        .expect("write agent memory");
    memory
        .write_entry(
            MemoryEntry::new(
                "mem-tool-note",
                "security",
                MemoryScope::Project,
                "Tool-verified security scan finding.",
                MemoryProvenance {
                    source: "scanner-tool".to_string(),
                    session_id: Some("sess-security".to_string()),
                    recorded_at_ms: 1_700_000_002_010,
                    trust_tier: TrustTier::Tool,
                    verified: true,
                    tags: vec!["security".to_string()],
                },
            )
            .expect("tool memory entry"),
            1_700_000_002_010,
        )
        .expect("write tool memory");

    let recalled = orchestrator
        .assemble(
            &ContextAssemblyRequest {
                session_id: "sess-security".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 1,
                fragments: vec![
                    make_fragment("sys-1", SegmentKind::System, TrustTier::User, "System."),
                    make_fragment(
                        "user-1",
                        SegmentKind::UserMessage,
                        TrustTier::User,
                        "Recall security notes.",
                    ),
                ],
                attachments: Vec::new(),
                requested_tool_names: Vec::new(),
                result_handles: Vec::new(),
                memory_query: Some(MemoryQuery {
                    query: "security".to_string(),
                    scope: Some(MemoryScope::Project),
                    tags: vec!["security".to_string()],
                    min_trust: None,
                    include_superseded: false,
                    limit: 10,
                    max_total_bytes: None,
                }),
                confirmed_watermark: None,
                capabilities: None,
                previous_plan_id: None,
                prefix_calibration: None,
                calibration_generation: 0,
                window_budget: None,
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            },
            &attachments,
            &ops,
            Some(&memory),
            None,
        )
        .expect("assemble with recalled memory");

    let mem_segments: Vec<&CanonicalSegment> = recalled
        .plan
        .dynamic_suffix_segments
        .iter()
        .filter(|seg| seg.kind == SegmentKind::MemoryRecall)
        .collect();
    assert_eq!(mem_segments.len(), 2);

    let agent_seg = mem_segments
        .iter()
        .find(|seg| seg.segment_id == "mem-agent-note")
        .expect("recalled agent memory segment");
    assert_eq!(agent_seg.trust_tier, TrustTier::Agent);
    assert!(agent_seg.trust_tier < TrustTier::User);

    let tool_seg = mem_segments
        .iter()
        .find(|seg| seg.segment_id == "mem-tool-note")
        .expect("recalled tool memory segment");
    assert_eq!(tool_seg.trust_tier, TrustTier::Tool);
    assert!(tool_seg.trust_tier < TrustTier::User);

    // Direct trust promotion attempt for MemoryRecall -> User is also blocked.
    let promotion_err = orchestrator
        .assemble(
            &ContextAssemblyRequest {
                session_id: "sess-security".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "axon-test-model".to_string(),
                provider_id: "loopback-mock".to_string(),
                turn_index: 1,
                fragments: vec![make_fragment(
                    "forged-mem",
                    SegmentKind::MemoryRecall,
                    TrustTier::User,
                    "Attempted trust escalation.",
                )],
                attachments: Vec::new(),
                requested_tool_names: Vec::new(),
                result_handles: Vec::new(),
                memory_query: None,
                confirmed_watermark: None,
                capabilities: None,
                previous_plan_id: None,
                prefix_calibration: None,
                calibration_generation: 0,
                window_budget: None,
                shared_peer_tokens: 0,
                checkpoint_dehydrate: false,
            },
            &attachments,
            &ops,
            None,
            None,
        )
        .expect_err("forged User-tier MemoryRecall must be rejected");
    assert!(matches!(
        promotion_err,
        ContextError::TrustPromotionForbidden {
            attempted: TrustTier::User,
            max_allowed: TrustTier::Tool,
            ..
        }
    ));
}

#[test]
fn e2e_prefix_calibration_and_tool_image_dehydration_roundtrip() {
    use axon_budget::PrefixUsageCalibrator;
    use axon_client_context::{ImageDehydrationPolicy, rehydrate_image_blob};
    use axon_protocol::{ProviderUsageReceipt, ToolCallMeta};

    let orchestrator = ContextOrchestrator {
        dehydration_policy: ImageDehydrationPolicy {
            preserve_recent_tool_rounds: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();

    let old_img = vec![0x89u8; 900_000];
    let old_ref = store
        .put(
            "img-old",
            "image/png",
            "blob://old",
            TrustTier::Tool,
            Some("Old capture".to_string()),
            &old_img,
        )
        .expect("store old image");
    let recent_ref = store
        .put(
            "img-new",
            "image/png",
            "blob://new",
            TrustTier::Tool,
            Some("Active capture".to_string()),
            &vec![0x42u8; 900_000],
        )
        .expect("store recent image");

    let mut a1 = make_fragment(
        "a1",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        "call old",
    );
    a1.tool_calls = vec![ToolCallMeta {
        call_id: "c1".to_string(),
        tool_name: "capture".to_string(),
        arguments_json: "{}".to_string(),
    }];
    let mut t1 = make_fragment(
        "t1",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        "old screenshot",
    );
    t1.tool_call_id = Some("c1".to_string());
    t1.tool_name = Some("capture".to_string());
    t1.attachments = vec![old_ref.clone()];

    let mut a2 = make_fragment(
        "a2",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        "call new",
    );
    a2.tool_calls = vec![ToolCallMeta {
        call_id: "c2".to_string(),
        tool_name: "capture".to_string(),
        arguments_json: "{}".to_string(),
    }];
    let mut t2 = make_fragment(
        "t2",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        "active screenshot",
    );
    t2.tool_call_id = Some("c2".to_string());
    t2.tool_name = Some("capture".to_string());
    t2.attachments = vec![recent_ref.clone()];

    let mut req = ContextAssemblyRequest {
        session_id: "sess-v2-cal".to_string(),
        session_mode: SessionMode::WarmSession,
        model_id: "axon-test-model".to_string(),
        provider_id: "openai".to_string(),
        turn_index: 1,
        fragments: vec![
            make_fragment(
                "sys-big",
                SegmentKind::System,
                TrustTier::User,
                "System rules ".repeat(400),
            ),
            a1,
            t1,
            a2,
            t2,
        ],
        attachments: Vec::new(),
        requested_tool_names: Vec::new(),
        result_handles: Vec::new(),
        memory_query: None,
        confirmed_watermark: None,
        capabilities: None,
        previous_plan_id: None,
        prefix_calibration: None,
        calibration_generation: 0,
        window_budget: None,
        shared_peer_tokens: 0,
        checkpoint_dehydrate: false,
    };

    let raw = orchestrator
        .assemble(&req, &store, &ops, None, None)
        .expect("raw assemble");
    assert!(!raw.used_prefix_calibration);
    assert!(raw.dehydrated_images.is_empty());

    let mut calibrator = PrefixUsageCalibrator::default();
    let receipt = ProviderUsageReceipt {
        total_input_tokens: Some(101),
        cached_input_tokens: Some(60),
        uncached_input_tokens: Some(41),
        cache_creation_input_tokens: Some(0),
        output_tokens: Some(10),
        provenance: UsageProvenance::RealProviderReceipt,
        raw_source: Some("openai".to_string()),
    };
    assert!(calibrator.record_settled_input_usage(raw.prefix_identity.clone(), &receipt));

    req.prefix_calibration = calibrator.active_calibration().cloned();
    let calibrated = orchestrator
        .assemble(&req, &store, &ops, None, None)
        .expect("calibrated assemble");
    assert!(calibrated.used_prefix_calibration);
    assert!(calibrated.effective_input_tokens < raw.effective_input_tokens);
    assert_eq!(
        calibrated.compaction_report.estimated_tokens_before,
        calibrated.effective_input_tokens
    );

    req.model_id = "switched-model".to_string();
    let invalidated = orchestrator
        .assemble(&req, &store, &ops, None, None)
        .expect("invalidated assemble");
    assert!(!invalidated.used_prefix_calibration);

    req.checkpoint_dehydrate = true;
    let dehydrated = orchestrator
        .assemble(&req, &store, &ops, None, None)
        .expect("dehydrated assemble");
    assert_eq!(dehydrated.dehydrated_images.len(), 1);
    assert_eq!(dehydrated.dehydrated_images[0].blob_sha256, old_ref.sha256);
    assert!(dehydrated.effective_input_tokens < raw.effective_input_tokens);
    let restored = rehydrate_image_blob(&store, &old_ref.sha256).expect("rehydrate blob");
    assert_eq!(restored, old_img);
}

#[test]
fn e2e_compaction_stop_closes_events_releases_lock_and_avoids_breaker_trip() {
    use axon_live_cut::{
        AtomicCancelSignal, CompactionCircuitBreaker, CompactionLock,
        run_compaction_with_guaranteed_closure,
    };
    use axon_session::{CompactionTerminalStatus, RolloutEvent, SessionLedger};

    let tmp = tempdir().expect("tempdir");
    let mut ledger = SessionLedger::create_new(
        tmp.path().join("session.jsonl"),
        "sess-stop",
        ProtocolVersion::CURRENT,
        "m",
        "p",
        1,
    )
    .expect("create ledger");
    let lock = CompactionLock::new();
    let mut breaker = CompactionCircuitBreaker::default();

    for i in 0..6u64 {
        let cmp_id = format!("cmp-stop-{i}");
        ledger
            .append_event(
                10 + i,
                RolloutEvent::CompactionStarted {
                    compaction_id: cmp_id.clone(),
                    turn_index: i + 1,
                    trigger_reason: "auto".to_string(),
                },
            )
            .expect("append started");
        assert!(ledger.has_open_compaction());

        let cancel = AtomicCancelSignal::new();
        cancel.cancel();
        let outcome = run_compaction_with_guaranteed_closure(
            &lock,
            &mut breaker,
            &cmp_id,
            Some(&cancel),
            || Ok(()),
            |status| {
                ledger
                    .append_compaction_closure(
                        20 + i,
                        cmp_id.clone(),
                        i + 1,
                        status,
                        None,
                        Some("stop".to_string()),
                    )
                    .map(|_| ())
                    .map_err(axon_live_cut::LiveCutError::Session)
            },
        )
        .expect("closure outcome");
        assert_eq!(outcome.status, CompactionTerminalStatus::CancelledByUser);
        assert!(outcome.lock_released);
        assert!(!ledger.has_open_compaction());
        assert!(!breaker.is_open());
        assert_eq!(breaker.consecutive_failures, 0);
        assert_eq!(breaker.user_cancel_count, i + 1);
    }

    let ok_id = "cmp-ok";
    ledger
        .append_event(
            100,
            RolloutEvent::CompactionStarted {
                compaction_id: ok_id.to_string(),
                turn_index: 7,
                trigger_reason: "auto".to_string(),
            },
        )
        .expect("append ok started");
    let ok_outcome = run_compaction_with_guaranteed_closure(
        &lock,
        &mut breaker,
        ok_id,
        None,
        || Ok("folded"),
        |status| {
            ledger
                .append_compaction_closure(101, ok_id, 7, status, Some("fold-1".to_string()), None)
                .map(|_| ())
                .map_err(axon_live_cut::LiveCutError::Session)
        },
    )
    .expect("normal compaction succeeds");
    assert_eq!(ok_outcome.status, CompactionTerminalStatus::Succeeded);
    assert!(ok_outcome.lock_released);
    assert!(!ledger.has_open_compaction());
}

#[test]
fn e2e_memory_snapshot_export_verify_tamper_and_import() {
    use axon_memory::{MemoryError, import_memory_snapshot, verify_memory_snapshot};

    let tmp = tempdir().expect("tempdir");
    let mut src = JsonlMemoryStore::open_or_create(tmp.path().join("src.jsonl")).expect("src");
    let e1 = MemoryEntry::new(
        "m1",
        "budget",
        MemoryScope::Project,
        "Calibrate prefix with 10% headroom",
        MemoryProvenance {
            source: "v2".to_string(),
            session_id: None,
            recorded_at_ms: 1,
            trust_tier: TrustTier::User,
            verified: true,
            tags: vec!["budget".to_string()],
        },
    )
    .unwrap();
    let e2 = MemoryEntry::new(
        "m2",
        "old-note",
        MemoryScope::Project,
        "Legacy heuristic only",
        MemoryProvenance {
            source: "v1".to_string(),
            session_id: None,
            recorded_at_ms: 2,
            trust_tier: TrustTier::Agent,
            verified: false,
            tags: vec![],
        },
    )
    .unwrap();
    let e3 = MemoryEntry::new(
        "m3",
        "new-note",
        MemoryScope::Project,
        "Unified calibration replaces raw.max",
        MemoryProvenance {
            source: "v2".to_string(),
            session_id: None,
            recorded_at_ms: 3,
            trust_tier: TrustTier::User,
            verified: true,
            tags: vec![],
        },
    )
    .unwrap();
    src.write_entry(e1, 1).unwrap();
    src.write_entry(e2, 2).unwrap();
    src.supersede_entry("m2", e3, 3).unwrap();

    let snap_path = tmp.path().join("memory.axsnap");
    let manifest = src.export_snapshot(&snap_path, true, 1000).expect("export");
    assert_eq!(manifest.entry_count, 3);
    let (_verified, entries) = verify_memory_snapshot(&snap_path).expect("verify");
    assert_eq!(entries.len(), 3);

    let mut dst = JsonlMemoryStore::open_or_create(tmp.path().join("dst.jsonl")).expect("dst");
    let first_imp = import_memory_snapshot(&snap_path, &mut dst, 2000).expect("import 1");
    assert_eq!(first_imp.imported_count, 3);
    assert_eq!(first_imp.skipped_duplicate_count, 0);
    let second_imp = import_memory_snapshot(&snap_path, &mut dst, 2001).expect("import 2");
    assert_eq!(second_imp.imported_count, 0);
    assert_eq!(second_imp.skipped_duplicate_count, 3);

    // 1-byte tamper in header, frame, and footer must fail closed without mutating target store.
    let original = std::fs::read(&snap_path).unwrap();
    for pos in [0usize, 30usize, original.len() - 8] {
        let mut tampered = original.clone();
        tampered[pos] ^= 0xFF;
        let bad_path = tmp.path().join(format!("bad-{pos}.axsnap"));
        std::fs::write(&bad_path, &tampered).unwrap();
        let err = verify_memory_snapshot(&bad_path).expect_err("tamper must fail");
        assert!(matches!(err, MemoryError::SnapshotCorrupted(_)));
        let mut clean_dst =
            JsonlMemoryStore::open_or_create(tmp.path().join(format!("clean-{pos}.jsonl")))
                .unwrap();
        assert!(import_memory_snapshot(&bad_path, &mut clean_dst, 3000).is_err());
        assert_eq!(clean_dst.record_count(), 0);
    }
}

#[test]
fn e2e_window_budget_semantics_and_prefill_heartbeat_label() {
    use axon_observability::{DEFAULT_PREFILL_HEARTBEAT_THRESHOLD_SECS, PrefillHeartbeat};
    use axon_protocol::{ContextWindowBudget, ContextWindowSemantics};

    let mut budget = ContextWindowBudget::new(128_000);
    budget.set_reported_context_window(Some(200_000));
    assert_eq!(budget.effective_window_tokens(), 200_000);
    budget.set_user_context_window(Some(64_000));
    assert_eq!(budget.effective_window_tokens(), 64_000);
    budget.set_user_context_window(None);
    assert_eq!(budget.effective_window_tokens(), 200_000);

    budget.semantics = ContextWindowSemantics::Independent;
    assert_eq!(budget.effective_budget_for_usage(50_000), 200_000);
    budget.semantics = ContextWindowSemantics::Shared;
    assert_eq!(budget.effective_budget_for_usage(50_000), 150_000);

    assert_eq!(DEFAULT_PREFILL_HEARTBEAT_THRESHOLD_SECS, 10);
    let hb = PrefillHeartbeat {
        turn_index: 3,
        elapsed_secs: 11,
        estimated_context_tokens: 8200,
    };
    assert_eq!(hb.status_label(), "Thinking... 11s · ~8200 tokens");
}

#[test]
fn e2e_w2b_memory_dynamic_suffix_zero_prefix_drift_evolver_and_pricing_honesty() {
    use axon_budget::ModelPricingCatalog;
    use axon_memory::{
        EvolutionPolicy, GateFailureReason, TrajectoryEventKind, TrajectoryEvolver,
        TrajectoryOutcomeEvent,
    };

    let dir = tempdir().expect("tempdir");
    let mut store =
        JsonlMemoryStore::open_or_create(dir.path().join("w2b_mem.jsonl")).expect("open memory");
    let attachments = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::new("mock-ops-w2b");
    let orchestrator = ContextOrchestrator::default();

    let sys = make_fragment(
        "sys-w2b",
        SegmentKind::System,
        TrustTier::User,
        "You are Axon Soma.",
    );
    let dev = make_fragment(
        "dev-w2b",
        SegmentKind::Developer,
        TrustTier::User,
        "Keep stable prefixes immutable.",
    );
    let user = make_fragment(
        "user-w2b",
        SegmentKind::UserMessage,
        TrustTier::User,
        "Run cargo test safely.",
    );

    let base_req = ContextAssemblyRequest {
        session_id: "sess-w2b-e2e".to_string(),
        session_mode: SessionMode::ColdStart,
        model_id: "gpt-4o".to_string(),
        provider_id: "mock".to_string(),
        turn_index: 1,
        fragments: vec![sys, dev, user],
        attachments: Vec::new(),
        requested_tool_names: Vec::new(),
        result_handles: Vec::new(),
        memory_query: None,
        confirmed_watermark: None,
        capabilities: None,
        previous_plan_id: None,
        prefix_calibration: None,
        calibration_generation: 0,
        window_budget: None,
        shared_peer_tokens: 0,
        checkpoint_dehydrate: false,
    };
    let out_no_mem = orchestrator
        .assemble(&base_req, &attachments, &ops, Some(&store), None)
        .expect("assemble without memory");

    // Distill candidate lesson -> block TrustTier::User elevation -> promote -> recall -> rollback.
    let mut evolver = TrajectoryEvolver::new(EvolutionPolicy::default()).expect("evolver");
    let events = vec![
        TrajectoryOutcomeEvent {
            event_id: "w2b-e1".to_string(),
            session_id: "sess-w2b-e2e".to_string(),
            turn_index: 1,
            timestamp_ms: 10,
            kind: TrajectoryEventKind::ToolFailure,
            tool_name: Some("run_command".to_string()),
            error_code: "timeout".to_string(),
            error_signature: "cargo test timed out under lock".to_string(),
            resolution_hint: Some("serialize cargo test runs with --locked --offline".to_string()),
            source_trust_tier: TrustTier::Tool,
            evidence_ref: "session:w2b/1".to_string(),
            tags: vec!["cargo".to_string()],
        },
        TrajectoryOutcomeEvent {
            event_id: "w2b-e2".to_string(),
            session_id: "sess-w2b-e2e".to_string(),
            turn_index: 2,
            timestamp_ms: 20,
            kind: TrajectoryEventKind::ToolFailure,
            tool_name: Some("run_command".to_string()),
            error_code: "timeout".to_string(),
            error_signature: "cargo test timed out under lock".to_string(),
            resolution_hint: Some("serialize cargo test runs with --locked --offline".to_string()),
            source_trust_tier: TrustTier::Tool,
            evidence_ref: "session:w2b/2".to_string(),
            tags: vec!["cargo".to_string()],
        },
    ];
    let extracted = evolver.ingest_events(&events, 30).expect("ingest");
    assert_eq!(extracted.candidate_ids.len(), 1);
    let cid = extracted.candidate_ids[0].clone();

    let blocked_user = evolver
        .evaluate_regression_gate(&cid, &store, TrustTier::User, &[])
        .expect("gate user");
    assert!(!blocked_user.passed);
    assert!(
        blocked_user
            .failures
            .contains(&GateFailureReason::TrustTierElevationBlocked)
    );

    let promoted = evolver
        .promote_candidate(&cid, &mut store, TrustTier::Agent, &[], 40)
        .expect("promote");
    assert!(promoted.promoted);
    let entry_id = promoted.entry_id.expect("promoted entry id");

    let mut req_with_mem = base_req;
    req_with_mem.memory_query = Some(MemoryQuery {
        query: "cargo test".to_string(),
        scope: None,
        tags: Vec::new(),
        min_trust: None,
        include_superseded: false,
        limit: 4,
        max_total_bytes: Some(2048),
    });
    let out_with_mem = orchestrator
        .assemble(&req_with_mem, &attachments, &ops, Some(&store), None)
        .expect("assemble with memory");
    assert_eq!(
        out_with_mem.plan.prefix_sha256,
        out_no_mem.plan.prefix_sha256
    );
    assert!(out_with_mem.recalled_memory_ids.contains(&entry_id));
    let recall_seg = out_with_mem
        .plan
        .dynamic_suffix_segments
        .iter()
        .find(|s| s.kind == SegmentKind::MemoryRecall)
        .expect("memory recall segment in dynamic suffix");
    assert!(recall_seg.trust_tier <= TrustTier::Tool);

    let rb = evolver
        .rollback_promoted(&cid, &mut store, "w2b rollback test", 50)
        .expect("rollback");
    assert_eq!(rb.rolled_back_entry_id, entry_id);

    // Pricing honesty: SimulatedMockServer must never produce billed USD; RealProviderReceipt does.
    let catalog = ModelPricingCatalog::builtin();
    let mock_receipt = ProviderUsageReceipt {
        total_input_tokens: Some(1_000),
        cached_input_tokens: Some(200),
        uncached_input_tokens: Some(800),
        cache_creation_input_tokens: None,
        output_tokens: Some(500),
        provenance: UsageProvenance::SimulatedMockServer,
        raw_source: None,
    };
    assert!(
        catalog
            .estimate_receipt_cost_usd("gpt-4o", &mock_receipt)
            .is_none()
    );

    let real_receipt = ProviderUsageReceipt {
        provenance: UsageProvenance::RealProviderReceipt,
        ..mock_receipt
    };
    let usd = catalog
        .estimate_receipt_cost_usd("gpt-4o", &real_receipt)
        .expect("real receipt cost");
    assert!(usd > 0.0);
}
