use std::fs;

use axon_budget::{BudgetLedger, BudgetLimits};
use axon_cache::CacheBreakpointPolicy;
use axon_live_cut::LiveCutPolicy;
use axon_memory::{
    JsonlMemoryStore, MemoryEntry, MemoryProvenance, MemoryQuery, MemoryScope, MemoryStore,
};
use axon_ops_adapter::{MockOpsProvider, OpsError, ResultStore};
use axon_protocol::{
    AttributedFragment, ConfirmedWatermark, ProviderUsageReceipt, SegmentKind, SessionMode,
    ToolAccessMode, ToolSchema, TrustTier, UsageProvenance,
};
use serde_json::json;
use tempfile::tempdir;

use crate::{
    AttachmentStore, ContextAssemblyRequest, ContextError, ContextOrchestrator,
    FileAttachmentStore, InMemoryAttachmentStore,
};

fn frag(id: &str, kind: SegmentKind, trust_tier: TrustTier, content: &str) -> AttributedFragment {
    AttributedFragment {
        id: id.to_string(),
        kind,
        trust_tier,
        source: "test".to_string(),
        content: content.to_string(),
        token_estimate: None,
        tool_calls: Vec::new(),
        tool_call_id: None,
        tool_name: None,
        attachments: Vec::new(),
    }
}

fn base_request(fragments: Vec<AttributedFragment>) -> ContextAssemblyRequest {
    ContextAssemblyRequest {
        session_id: "sess-ctx-1".to_string(),
        session_mode: SessionMode::ColdStart,
        model_id: "gpt-test".to_string(),
        provider_id: "openai".to_string(),
        turn_index: 1,
        fragments,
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
    }
}

#[test]
fn rejects_trust_promotion_for_compacted_summary_tool_output_and_memory_recall() {
    let orch = ContextOrchestrator::default();
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();

    let summary_req = base_request(vec![frag(
        "sum-1",
        SegmentKind::CompactedSummary,
        TrustTier::User,
        "promoted summary",
    )]);
    assert_eq!(
        orch.assemble(&summary_req, &store, &ops, None, None),
        Err(ContextError::TrustPromotionForbidden {
            fragment_id: "sum-1".to_string(),
            attempted: TrustTier::User,
            max_allowed: TrustTier::Agent,
        })
    );

    let tool_req = base_request(vec![frag(
        "tool-1",
        SegmentKind::ToolOutput,
        TrustTier::User,
        "promoted tool output",
    )]);
    assert_eq!(
        orch.assemble(&tool_req, &store, &ops, None, None),
        Err(ContextError::TrustPromotionForbidden {
            fragment_id: "tool-1".to_string(),
            attempted: TrustTier::User,
            max_allowed: TrustTier::Tool,
        })
    );

    let memory_req = base_request(vec![frag(
        "mem-1",
        SegmentKind::MemoryRecall,
        TrustTier::User,
        "promoted recall",
    )]);
    assert_eq!(
        orch.assemble(&memory_req, &store, &ops, None, None),
        Err(ContextError::TrustPromotionForbidden {
            fragment_id: "mem-1".to_string(),
            attempted: TrustTier::User,
            max_allowed: TrustTier::Tool,
        })
    );
}

#[test]
fn in_memory_attachment_store_roundtrip_and_tamper_rejection() {
    let mut store = InMemoryAttachmentStore::new();
    let bytes = b"hello attachment payload";
    let mut att = store
        .put(
            "att-1",
            "text/plain",
            "memory://att-1",
            TrustTier::User,
            Some("note.txt".to_string()),
            bytes,
        )
        .expect("put attachment");

    assert_eq!(store.get(&att.sha256).expect("get attachment"), bytes);
    store.verify(&att).expect("verify intact attachment");

    // Mutate digest to another valid 64-hex string -> not found.
    let missing_sha = "a".repeat(64);
    att.sha256 = missing_sha.clone();
    assert_eq!(
        store.verify(&att),
        Err(ContextError::AttachmentNotFound(missing_sha))
    );

    // Attach verified mixed-trust attachments through orchestrator -> min trust, never promoted.
    let att_user = store
        .put(
            "att-u",
            "text/plain",
            "mem://u",
            TrustTier::User,
            None,
            b"user",
        )
        .expect("put user att");
    let att_tool = store
        .put(
            "att-t",
            "text/plain",
            "mem://t",
            TrustTier::Tool,
            None,
            b"tool",
        )
        .expect("put tool att");
    let mut req = base_request(vec![frag(
        "sys",
        SegmentKind::System,
        TrustTier::User,
        "sys",
    )]);
    req.attachments = vec![att_user, att_tool];

    let orch = ContextOrchestrator::default();
    let ops = MockOpsProvider::default();
    let outcome = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("assemble with attachments");
    assert_eq!(outcome.verified_attachments.len(), 2);
    let att_seg = outcome
        .plan
        .dynamic_suffix_segments
        .iter()
        .find(|s| s.kind == SegmentKind::AttachmentContext)
        .expect("attachment context segment");
    assert_eq!(att_seg.trust_tier, TrustTier::Tool);
    assert_eq!(att_seg.attachments.len(), 2);
}

#[test]
fn file_attachment_store_roundtrip_tamper_and_path_traversal_rejection() {
    let dir = tempdir().expect("tempdir");
    let mut store = FileAttachmentStore::open_or_create(dir.path()).expect("open file store");
    let att = store
        .put(
            "img-1",
            "image/png",
            "file://img-1.png",
            TrustTier::Tool,
            Some("diagram".to_string()),
            b"png-bytes-v1",
        )
        .expect("put file attachment");

    assert_eq!(store.get(&att.sha256).expect("read back"), b"png-bytes-v1");
    store.verify(&att).expect("verify file attachment");

    // Path traversal attempts must be rejected before joining paths.
    for bad in ["../escape", "..\\escape", "abc/def", &"g".repeat(64)] {
        assert!(matches!(store.get(bad), Err(ContextError::InvalidInput(_))));
    }

    // Tamper blob on disk -> AttachmentDigestMismatch.
    let blob_path = store.root().join(format!("{}.blob", att.sha256));
    fs::write(&blob_path, b"tampered-bytes").expect("tamper blob");
    assert!(matches!(
        store.verify(&att),
        Err(ContextError::AttachmentDigestMismatch { id, .. }) if id == "img-1"
    ));
}

#[test]
fn progressive_tool_schema_loading_and_legacy_tool_rejection() {
    let orch = ContextOrchestrator::default();
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();
    ops.register_tool(
        ToolSchema {
            name: "read_file".to_string(),
            description: "Read a workspace file".to_string(),
            access_mode: ToolAccessMode::ReadOnly,
            input_schema: json!({"type": "object"}),
            idempotent: true,
        },
        vec!["fs".to_string()],
        "file content",
    )
    .expect("register read_file");

    let mut req = base_request(vec![frag(
        "sys",
        SegmentKind::System,
        TrustTier::User,
        "sys",
    )]);
    req.requested_tool_names = vec!["read_file".to_string()];
    let outcome = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("progressive schema load");
    assert_eq!(outcome.loaded_tool_schemas.len(), 1);
    assert_eq!(outcome.plan.active_tools.len(), 1);
    assert_eq!(outcome.plan.active_tools[0].name, "read_file");

    for legacy in ["FastCtx", "ops_job_start"] {
        let mut bad_req = base_request(vec![frag(
            "sys",
            SegmentKind::System,
            TrustTier::User,
            "sys",
        )]);
        bad_req.requested_tool_names = vec![legacy.to_string()];
        let err = orch
            .assemble(&bad_req, &store, &ops, None, None)
            .expect_err("must reject legacy tool");
        assert!(matches!(
            err,
            ContextError::Ops(OpsError::LegacyApiForbidden(_))
        ));
    }
}

#[test]
fn offloaded_result_handle_preview_ingested_as_tool_output() {
    let orch = ContextOrchestrator::new(
        LiveCutPolicy::default(),
        CacheBreakpointPolicy::default(),
        16,
    );
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();
    let handle = ops
        .put("0123456789abcdef_extra_tail_bytes".to_string())
        .expect("offload payload");

    let mut req = base_request(vec![frag(
        "sys",
        SegmentKind::System,
        TrustTier::User,
        "sys",
    )]);
    req.result_handles = vec![handle.clone()];

    let outcome = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("assemble with result handle");
    let preview_seg = outcome
        .plan
        .dynamic_suffix_segments
        .iter()
        .find(|s| s.segment_id == format!("result-preview-{}", handle.id))
        .expect("preview segment");
    assert_eq!(preview_seg.kind, SegmentKind::ToolOutput);
    assert_eq!(preview_seg.trust_tier, TrustTier::Tool);
    assert_eq!(preview_seg.content, "0123456789abcdef");
}

#[test]
fn jsonl_memory_store_recall_ingested_without_trust_promotion() {
    let dir = tempdir().expect("tempdir");
    let mut mem = JsonlMemoryStore::open_or_create(dir.path().join("mem.jsonl")).expect("open mem");
    let entry = MemoryEntry::new(
        "mem-arch-1",
        "cache-policy",
        MemoryScope::Project,
        "Prefix cache stability requires canonical LF newlines.",
        MemoryProvenance {
            source: "session-replay".to_string(),
            session_id: Some("sess-old".to_string()),
            recorded_at_ms: 1_700_000_000_000,
            trust_tier: TrustTier::Agent,
            verified: true,
            tags: vec!["cache".to_string()],
        },
    )
    .expect("valid memory entry");
    mem.write_entry(entry, 1_700_000_000_000)
        .expect("write entry");

    let mut req = base_request(vec![frag(
        "sys",
        SegmentKind::System,
        TrustTier::User,
        "sys",
    )]);
    req.memory_query = Some(MemoryQuery {
        query: "cache stability".to_string(),
        scope: Some(MemoryScope::Project),
        tags: vec!["cache".to_string()],
        min_trust: None,
        include_superseded: false,
        limit: 4,
        max_total_bytes: None,
    });

    let orch = ContextOrchestrator::default();
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();
    let outcome = orch
        .assemble(&req, &store, &ops, Some(&mem), None)
        .expect("assemble with memory recall");
    assert_eq!(outcome.recalled_memory_ids, vec!["mem-arch-1".to_string()]);
    let mem_seg = outcome
        .plan
        .dynamic_suffix_segments
        .iter()
        .find(|s| s.segment_id == "mem-arch-1")
        .expect("recalled segment");
    assert_eq!(mem_seg.kind, SegmentKind::MemoryRecall);
    assert_eq!(mem_seg.trust_tier, TrustTier::Agent);
}

#[test]
fn budget_ledger_hard_limit_blocks_real_billing_and_isolates_simulated_receipts() {
    let orch = ContextOrchestrator::default();
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();
    let req = base_request(vec![frag(
        "sys",
        SegmentKind::System,
        TrustTier::User,
        "sys",
    )]);

    let mut ledger = BudgetLedger::new(BudgetLimits {
        soft_token_limit: Some(80),
        hard_token_limit: Some(100),
        soft_cost_micros_limit: None,
        hard_cost_micros_limit: None,
    })
    .expect("valid limits");

    // Simulated mock receipt far above hard limit must NEVER block or warn.
    let sim_receipt = ProviderUsageReceipt {
        total_input_tokens: Some(500),
        cached_input_tokens: None,
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: Some(500),
        provenance: UsageProvenance::SimulatedMockServer,
        raw_source: Some("mock-server".to_string()),
    };
    ledger
        .record_receipt(&sim_receipt, Some(999_999))
        .expect("record simulated receipt");
    let sim_outcome = orch
        .assemble(&req, &store, &ops, None, Some(&ledger))
        .expect("simulated usage must not block");
    assert!(sim_outcome.budget_warnings.is_empty());

    // Real receipt hitting soft limit emits warning without blocking.
    let soft_real = ProviderUsageReceipt {
        total_input_tokens: Some(60),
        cached_input_tokens: None,
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: Some(25),
        provenance: UsageProvenance::RealProviderReceipt,
        raw_source: Some("provider-api".to_string()),
    };
    ledger
        .record_real_billing_receipt(&soft_real, Some(10))
        .expect("record soft real receipt");
    let soft_outcome = orch
        .assemble(&req, &store, &ops, None, Some(&ledger))
        .expect("soft limit should warn only");
    assert_eq!(soft_outcome.budget_warnings.len(), 1);

    // Real receipt reaching hard limit (85 + 15 = 100 >= 100) blocks assembly.
    let hard_real = ProviderUsageReceipt {
        total_input_tokens: Some(10),
        cached_input_tokens: None,
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: Some(5),
        provenance: UsageProvenance::RealProviderReceipt,
        raw_source: Some("provider-api".to_string()),
    };
    ledger
        .record_real_billing_receipt(&hard_real, Some(5))
        .expect("record hard real receipt");
    assert!(matches!(
        orch.assemble(&req, &store, &ops, None, Some(&ledger)),
        Err(ContextError::BudgetHardLimitBlocked(_))
    ));
}

#[test]
fn live_cut_watermark_preservation_end_to_end() {
    let orch = ContextOrchestrator::new(
        LiveCutPolicy {
            trigger_total_tokens: 40,
            target_total_tokens: 20,
            preserve_recent_tail_segments: 1,
            chars_per_token_estimate: 4,
            max_summary_bytes: 512,
            preserve_confirmed_prefix: true,
            ..LiveCutPolicy::default()
        },
        CacheBreakpointPolicy::default(),
        4096,
    );
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();

    let turn1_req = base_request(vec![
        frag(
            "sys-1",
            SegmentKind::System,
            TrustTier::User,
            "System instructions.",
        ),
        frag(
            "dev-1",
            SegmentKind::Developer,
            TrustTier::User,
            "Developer rules.",
        ),
        frag(
            "u-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            "Initial prompt.",
        ),
    ]);
    let turn1 = orch
        .assemble(&turn1_req, &store, &ops, None, None)
        .expect("turn 1 assemble");
    let watermark = ConfirmedWatermark {
        turn_index: 1,
        prefix_sha256: turn1.plan.prefix_sha256.clone(),
        confirmed_segment_count: turn1.plan.stable_prefix_segments.len(),
    };

    let long_body = "x".repeat(240);
    let mut turn2_req = base_request(vec![
        frag(
            "sys-1",
            SegmentKind::System,
            TrustTier::User,
            "System instructions.",
        ),
        frag(
            "dev-1",
            SegmentKind::Developer,
            TrustTier::User,
            "Developer rules.",
        ),
        frag("u-1", SegmentKind::UserMessage, TrustTier::User, &long_body),
        frag(
            "a-1",
            SegmentKind::AssistantMessage,
            TrustTier::Agent,
            &long_body,
        ),
        frag(
            "u-2",
            SegmentKind::UserMessage,
            TrustTier::User,
            "Latest question.",
        ),
    ]);
    turn2_req.session_mode = SessionMode::WarmSession;
    turn2_req.turn_index = 2;
    turn2_req.confirmed_watermark = Some(watermark);
    turn2_req.previous_plan_id = Some(turn1.plan.plan_id);

    let turn2 = orch
        .assemble(&turn2_req, &store, &ops, None, None)
        .expect("turn 2 live-cut assemble");
    assert!(turn2.compaction_report.triggered);
    assert!(turn2.compaction_report.prefix_preserved);
    assert!(turn2.summary_segment.is_some());
    assert_eq!(turn2.plan.prefix_sha256, turn1.plan.prefix_sha256);
    assert_eq!(turn2.plan.reused_from_plan_id, Some(turn1.plan.plan_id));
}

#[test]
fn deterministic_prompt_plan_fingerprint_across_identical_assemblies() {
    let orch = ContextOrchestrator::default();
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();

    let req = base_request(vec![
        frag(
            "sys",
            SegmentKind::System,
            TrustTier::User,
            "Line1\r\nLine2",
        ),
        frag(
            "u1",
            SegmentKind::UserMessage,
            TrustTier::User,
            "Hello world",
        ),
    ]);

    let first = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("first");
    let second = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("second");

    assert_eq!(first.plan.plan_id, second.plan.plan_id);
    assert_eq!(first.plan.plan_fingerprint, second.plan.plan_fingerprint);
    assert_eq!(first.plan.prefix_sha256, second.plan.prefix_sha256);
}

#[test]
fn prefix_calibration_replaces_heuristic_and_invalidates_on_identity_change() {
    use axon_protocol::PrefixUsageCalibration;

    let orch = ContextOrchestrator::default();
    let store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();

    let big_system = "System rules ".repeat(400);
    let mut req = base_request(vec![
        frag("sys-1", SegmentKind::System, TrustTier::User, &big_system),
        frag("u-1", SegmentKind::UserMessage, TrustTier::User, "Hello"),
    ]);

    let first = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("first assemble");
    assert!(!first.used_prefix_calibration);
    assert!(first.effective_input_tokens > 1000);

    // Settled usage smaller than heuristic + 10% headroom must NOT be inflated by raw.max().
    req.prefix_calibration = Some(PrefixUsageCalibration::new(
        first.prefix_identity.clone(),
        101,
    ));
    let second = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("second calibrated assemble");
    assert!(second.used_prefix_calibration);
    assert!(second.effective_input_tokens < first.effective_input_tokens);
    assert_eq!(
        second.compaction_report.estimated_tokens_before,
        second.effective_input_tokens
    );

    // Changing model id invalidates the calibration immediately.
    req.model_id = "other-model".to_string();
    let switched = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("model switched assemble");
    assert!(!switched.used_prefix_calibration);
}

#[test]
fn checkpoint_dehydrates_historical_tool_images_and_rehydrates_blob() {
    use crate::rehydrate_image_blob;
    use axon_protocol::ToolCallMeta;

    let orch = ContextOrchestrator {
        dehydration_policy: crate::ImageDehydrationPolicy {
            preserve_recent_tool_rounds: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut store = InMemoryAttachmentStore::new();
    let ops = MockOpsProvider::default();
    let img_bytes = vec![0x89u8; 900_000];
    let img_ref = store
        .put(
            "shot-1",
            "image/png",
            "blob://shot-1",
            TrustTier::Tool,
            Some("Old screenshot".to_string()),
            &img_bytes,
        )
        .expect("put image");
    let recent_ref = store
        .put(
            "shot-2",
            "image/png",
            "blob://shot-2",
            TrustTier::Tool,
            Some("Active screenshot".to_string()),
            &vec![0x42u8; 900_000],
        )
        .expect("put recent image");

    let mut call_1 = frag(
        "a-1",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        "calling old",
    );
    call_1.tool_calls = vec![ToolCallMeta {
        call_id: "c1".to_string(),
        tool_name: "capture".to_string(),
        arguments_json: "{}".to_string(),
    }];
    let mut out_1 = frag(
        "t-1",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        "old image output",
    );
    out_1.tool_call_id = Some("c1".to_string());
    out_1.tool_name = Some("capture".to_string());
    out_1.attachments = vec![img_ref.clone()];

    let mut call_2 = frag(
        "a-2",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        "calling recent",
    );
    call_2.tool_calls = vec![ToolCallMeta {
        call_id: "c2".to_string(),
        tool_name: "capture".to_string(),
        arguments_json: "{}".to_string(),
    }];
    let mut out_2 = frag(
        "t-2",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        "recent image output",
    );
    out_2.tool_call_id = Some("c2".to_string());
    out_2.tool_name = Some("capture".to_string());
    out_2.attachments = vec![recent_ref.clone()];

    let mut req = base_request(vec![
        frag("sys", SegmentKind::System, TrustTier::User, "sys"),
        call_1,
        out_1,
        call_2,
        out_2,
    ]);
    let raw = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("raw assemble");
    assert!(raw.dehydrated_images.is_empty());

    req.checkpoint_dehydrate = true;
    let dehydrated = orch
        .assemble(&req, &store, &ops, None, None)
        .expect("dehydrated assemble");
    assert_eq!(dehydrated.dehydrated_images.len(), 1);
    assert_eq!(dehydrated.dehydrated_images[0].blob_sha256, img_ref.sha256);
    assert!(dehydrated.effective_input_tokens < raw.effective_input_tokens);

    let rehydrated = rehydrate_image_blob(&store, &img_ref.sha256).expect("rehydrate");
    assert_eq!(rehydrated, img_bytes);
}
