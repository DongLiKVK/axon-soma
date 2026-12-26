#![forbid(unsafe_code)]

//! Offline full-stack integration suite for modularized `soma_core::bridge` (Wave-1).

use std::convert::Infallible;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_budget::BudgetLimits;
use axon_memory::{
    CandidateStatus, GateFailureReason, MemoryQuery, MemoryScope, RegressionGateCase,
    TrajectoryEventKind, TrajectoryOutcomeEvent,
};
use axon_ops_adapter::PermissionMode;
use axon_protocol::{TrustTier, UsageProvenance, base64_encode};
use http::header::CONTENT_TYPE;
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use soma_core::sandbox::SandboxProfile;
use soma_core::{
    AddDiffAnnotationRequest, AttachClientRequest, AxonEngineConfig, BridgeConfig,
    CompactSessionRequest, ConfigureGatewayRequest, CreateSessionRequest, FeedAnnotationsRequest,
    ForkSessionRequest, GatewayApiFormat, InvokeToolRequest, ManagedSandboxAvailability,
    PromoteCandidateRequest, ResolveApprovalRequest, RewindSessionRequest,
    RollbackCandidateRequest, SessionBridge, SessionReflectionRequest, SubmitTurnRequest,
    UploadAttachmentRequest, ViewMode, WorkspacePermissionRules, WriteMemoryRequest,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

fn open_test_bridge(
    data_dir: &std::path::Path,
    workspace_root: &std::path::Path,
    engine: Option<AxonEngineConfig>,
) -> SessionBridge {
    SessionBridge::open(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(workspace_root.to_path_buf()),
        gateway: None,
        engine,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open test bridge")
}

fn create_session(bridge: &SessionBridge, session_id: &str) {
    bridge
        .create_session(CreateSessionRequest {
            session_id: session_id.to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock-provider".to_string(),
            timestamp_ms: 1_000,
        })
        .expect("create session");
}

fn memory_query(text: &str) -> MemoryQuery {
    MemoryQuery {
        query: text.to_string(),
        scope: None,
        tags: Vec::new(),
        min_trust: None,
        include_superseded: false,
        limit: 20,
        max_total_bytes: None,
    }
}

#[tokio::test]
async fn v4_session_lifecycle_attach_detach_and_modes_regression() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);

    assert!(
        bridge
            .create_session(CreateSessionRequest {
                session_id: "../bad".to_string(),
                model_id: "m".to_string(),
                provider_id: "p".to_string(),
                timestamp_ms: 1,
            })
            .is_err()
    );

    create_session(&bridge, "sess-life");
    assert!(
        bridge
            .create_session(CreateSessionRequest {
                session_id: "sess-life".to_string(),
                model_id: "m".to_string(),
                provider_id: "p".to_string(),
                timestamp_ms: 2,
            })
            .is_err()
    );
    assert_eq!(bridge.active_session_count(), 1);
    assert_eq!(bridge.list_sessions().expect("list").len(), 1);

    let detail = bridge
        .attach_client(
            "sess-life",
            AttachClientRequest {
                client_id: "tui-1".to_string(),
                surface: ViewMode::GeekTui,
                attached_at_ms: 1_010,
                switch_view_mode: true,
            },
        )
        .expect("attach");
    assert_eq!(detail.summary.view_mode, ViewMode::GeekTui);
    assert_eq!(detail.summary.attached_clients.len(), 1);

    let sw = bridge
        .switch_view_mode("sess-life", ViewMode::NativeTui)
        .expect("switch view");
    assert_eq!(sw.view_mode, ViewMode::NativeTui);

    let pm = bridge
        .set_permission_mode("sess-life", PermissionMode::PlanOnly)
        .expect("switch perm");
    assert_eq!(pm.permission_mode, PermissionMode::PlanOnly);

    let page = bridge
        .list_records_page("sess-life", None, 10)
        .expect("records page");
    assert!(page.total_records >= 1);
    assert_eq!(page.session_id, "sess-life");

    let audit = bridge.export_audit("sess-life").expect("audit");
    assert_eq!(audit.session_id, "sess-life");

    let _econ = bridge.cache_economics("sess-life").expect("cache econ");
    let usage = bridge.usage_calls("sess-life").expect("usage calls");
    assert!(usage.calls.is_empty());

    let detached = bridge.detach_client("sess-life", "tui-1").expect("detach");
    assert!(detached.attached_clients.is_empty());

    let resumed = bridge.resume_session("sess-life").expect("resume");
    assert_eq!(resumed.summary.session_id, "sess-life");
}

#[tokio::test]
async fn v4_dry_run_turn_memory_recall_and_compaction_regression() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-dry");

    bridge
        .write_memory(WriteMemoryRequest {
            entry_id: "mem-arch-1".to_string(),
            topic: "architecture".to_string(),
            scope: MemoryScope::Project,
            content: "Bridge split preserves all public SessionBridge signatures.".to_string(),
            source: "manual-note".to_string(),
            session_id: Some("sess-dry".to_string()),
            recorded_at_ms: 1_000,
            trust_tier: TrustTier::User,
            verified: true,
            tags: vec!["bridge".to_string()],
        })
        .expect("write memory");

    let recalled = bridge
        .recall_memory(&memory_query("SessionBridge signatures"))
        .expect("recall");
    assert_eq!(recalled.len(), 1);
    assert_eq!(recalled[0].entry.entry_id, "mem-arch-1");

    let outcome = bridge
        .submit_turn(
            "sess-dry",
            SubmitTurnRequest {
                content: "Check SessionBridge signatures".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: Some(memory_query("SessionBridge signatures")),
                dry_run: true,
                stream: false,
                max_tool_rounds: None,
                attachment_ids: Vec::new(),
                timestamp_ms: 1_100,
            },
        )
        .await
        .expect("dry run turn");
    assert_eq!(outcome.turn_index, 1);
    assert!(outcome.output_text.is_none());
    assert!(
        outcome
            .recalled_memory_ids
            .contains(&"mem-arch-1".to_string())
    );

    let compact = bridge
        .compact_session(
            "sess-dry",
            CompactSessionRequest {
                title: Some("manual-check".to_string()),
                summary: None,
                timestamp_ms: 1_200,
            },
        )
        .expect("compact");
    assert!(compact.ok);
    let (locked, _breaker, open_cmp) = bridge
        .compaction_status("sess-dry")
        .expect("compaction status");
    assert!(!locked);
    assert!(!open_cmp);

    let forked = bridge
        .fork_session(
            "sess-dry",
            ForkSessionRequest {
                target_turn: 1,
                new_session_id: "sess-dry-fork".to_string(),
                timestamp_ms: 1_300,
            },
        )
        .expect("fork");
    assert_eq!(forked.session_id, "sess-dry-fork");
}

#[tokio::test]
async fn v4_tool_invocation_approval_gate_and_rejection_regression() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    fs::write(ws.path().join("hello.txt"), "original").expect("seed file");

    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-tools");

    let tools = bridge.tools_overview().expect("tools overview");
    assert!(tools.tools.iter().any(|t| t.name == "read_file"));
    assert!(tools.tools.iter().any(|t| t.name == "write_file"));

    let read_res = bridge
        .invoke_tool_async(
            "sess-tools",
            InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: json!({ "path": "hello.txt" }),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("read_file");
    assert_eq!(read_res.status, "executed");
    assert!(read_res.result.as_ref().is_some_and(|r| r.ok));

    let write_pending = bridge
        .invoke_tool_async(
            "sess-tools",
            InvokeToolRequest {
                tool_name: "write_file".to_string(),
                arguments: json!({ "path": "hello.txt", "content": "updated-reject" }),
                timestamp_ms: 2_010,
            },
        )
        .await
        .expect("write_file pending");
    assert_eq!(write_pending.status, "approval_required");
    let reject_id = write_pending
        .approval
        .as_ref()
        .expect("approval")
        .approval_id
        .clone();
    assert_eq!(bridge.list_approvals("sess-tools").expect("list").len(), 1);

    let rejected = bridge
        .resolve_approval(
            "sess-tools",
            &reject_id,
            ResolveApprovalRequest {
                approve: false,
                scope: soma_core::ApprovalScope::Once,
                reason: Some("rejected in integration test".to_string()),
                continue_turn: Some(false),
                timestamp_ms: 2_020,
            },
        )
        .await
        .expect("reject");
    assert_eq!(rejected.status, "rejected");
    assert_eq!(
        fs::read_to_string(ws.path().join("hello.txt")).expect("read"),
        "original"
    );

    let write_pending2 = bridge
        .invoke_tool_async(
            "sess-tools",
            InvokeToolRequest {
                tool_name: "write_file".to_string(),
                arguments: json!({ "path": "hello.txt", "content": "updated-approve" }),
                timestamp_ms: 2_030,
            },
        )
        .await
        .expect("write_file pending 2");
    let approve_id = write_pending2
        .approval
        .as_ref()
        .expect("approval 2")
        .approval_id
        .clone();
    let approved = bridge
        .resolve_approval(
            "sess-tools",
            &approve_id,
            ResolveApprovalRequest {
                approve: true,
                scope: soma_core::ApprovalScope::Once,
                reason: None,
                continue_turn: Some(false),
                timestamp_ms: 2_040,
            },
        )
        .await
        .expect("approve");
    assert_eq!(approved.status, "executed");
    assert_eq!(
        fs::read_to_string(ws.path().join("hello.txt")).expect("read"),
        "updated-approve"
    );

    let cps = bridge.list_checkpoints("sess-tools").expect("checkpoints");
    assert!(!cps.is_empty());
    let cp_id = cps[0].checkpoint_id.clone();

    let preview = bridge
        .rewind_session(
            "sess-tools",
            RewindSessionRequest {
                checkpoint_id: cp_id.clone(),
                preview: true,
            },
        )
        .expect("rewind preview");
    assert!(preview.preview);
    assert!(preview.restore_preview.is_some());

    let restored = bridge
        .rewind_session(
            "sess-tools",
            RewindSessionRequest {
                checkpoint_id: cp_id,
                preview: false,
            },
        )
        .expect("rewind apply");
    assert!(restored.restore_report.is_some());
    assert_eq!(
        fs::read_to_string(ws.path().join("hello.txt")).expect("read"),
        "original"
    );
}

#[tokio::test]
async fn v4_live_mock_gateway_turn_and_auto_tool_loop_regression() {
    let round = Arc::new(AtomicUsize::new(0));
    let round_srv = Arc::clone(&round);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let counter = Arc::clone(&round_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let step = counter.fetch_add(1, Ordering::SeqCst);
                    async move {
                        let body = if step == 0 {
                            concat!(
                                "data: {\"id\":\"c1\",\"model\":\"mock-gpt\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc-1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"note.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        } else {
                            concat!(
                                "data: {\"id\":\"c2\",\"model\":\"mock-gpt\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done reading note\"}}]}\n\n",
                                "data: {\"id\":\"c2\",\"model\":\"mock-gpt\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":16}}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(body)))
                                .expect("build mock sse"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    fs::write(ws.path().join("note.txt"), "bridge-v4-content").expect("note");

    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-gw");
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("mock-openai".to_string()),
            endpoint_url: Some(format!("http://{addr}/v1/chat/completions")),
            default_model: Some("mock-gpt".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            api_key: Some("test-key".to_string()),
            api_key_env: None,
            timeout_ms: Some(5_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        })
        .expect("configure gateway");

    let outcome = bridge
        .submit_turn(
            "sess-gw",
            SubmitTurnRequest {
                content: "Read note.txt".to_string(),
                requested_tool_names: vec!["read_file".to_string()],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                attachment_ids: Vec::new(),
                timestamp_ms: 3_000,
            },
        )
        .await
        .expect("live turn");

    assert_eq!(outcome.output_text.as_deref(), Some("done reading note"));
    assert!(outcome.confirmed_watermark.is_some());
    assert!(outcome.usage.is_some());
    let calls = bridge.usage_calls("sess-gw").expect("usage calls");
    assert_eq!(calls.calls.len(), 2);
    assert_eq!(round.load(Ordering::SeqCst), 2);
    srv.abort();
}

#[tokio::test]
async fn v4_annotations_workspace_config_attachments_and_skills_regression() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-misc");

    let ann = bridge
        .add_annotation(
            "sess-misc",
            AddDiffAnnotationRequest {
                file_path: "src/lib.rs".to_string(),
                start_line: 10,
                end_line: Some(12),
                comment: "Check error handling".to_string(),
                side: Some("right".to_string()),
                timestamp_ms: 4_000,
            },
        )
        .expect("add annotation");
    assert_eq!(bridge.list_annotations("sess-misc").expect("list").len(), 1);
    let fed = bridge
        .feed_annotations(
            "sess-misc",
            FeedAnnotationsRequest {
                instruction: Some("Dry run review".to_string()),
                dry_run: true,
                stream: false,
                clear_after_feed: true,
                timestamp_ms: 4_010,
            },
        )
        .await
        .expect("feed");
    assert_eq!(fed.annotation_count, 1);
    assert!(fed.cleared);
    assert!(!bridge.delete_annotation("sess-misc", &ann.id).expect("del"));
    assert_eq!(bridge.clear_annotations("sess-misc").expect("clear"), 0);

    let ws_view = bridge.workspace_view();
    assert!(!ws_view.workspace_root.is_empty());
    let cfg_view = bridge.config_view();
    assert_eq!(
        SandboxProfile::parse_str(&cfg_view.config.sandbox_profile),
        Some(cfg_view.sandbox_probe.requested)
    );
    let rules = WorkspacePermissionRules::default();
    let saved_rules = bridge.save_permission_rules(rules).expect("save rules");
    assert_eq!(bridge.permission_rules(), saved_rules);

    let att = bridge
        .upload_attachment(UploadAttachmentRequest {
            filename: "tiny.png".to_string(),
            media_type: "image/png".to_string(),
            data_base64: base64_encode(b"fake-png-bytes"),
        })
        .expect("upload attachment");
    assert_eq!(bridge.list_attachments().len(), 1);
    let att_detail = bridge.get_attachment(&att.id).expect("get attachment");
    assert!(att_detail.data_url.starts_with("data:image/png;base64,"));

    let _skills = bridge.list_skills();
    let _cmds = bridge.list_commands();
}

#[tokio::test]
async fn v4_memory_evolve_distills_failed_tools_into_candidate_without_polluting_memory() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-evolve-1");

    for ts in [5_000_u64, 5_010] {
        let res = bridge
            .invoke_tool_async(
                "sess-evolve-1",
                InvokeToolRequest {
                    tool_name: "read_file".to_string(),
                    arguments: json!({ "path": "does-not-exist.txt" }),
                    timestamp_ms: ts,
                },
            )
            .await
            .expect("invoke missing read_file");
        assert!(res.result.as_ref().is_some_and(|r| !r.ok));
    }

    let report = bridge
        .reflect_session_trajectory(
            "sess-evolve-1",
            SessionReflectionRequest {
                additional_events: Vec::new(),
                timestamp_ms: 5_100,
            },
        )
        .expect("reflect");
    assert!(!report.promoted_to_long_term_memory);
    assert_eq!(report.extracted_from_rollout, 2);
    assert_eq!(report.extraction.ingested_events, 2);
    assert_eq!(report.candidates.len(), 1);
    let cand = &report.candidates[0];
    assert_eq!(cand.status, CandidateStatus::Candidate);
    assert_eq!(cand.source_trust_tier, TrustTier::Tool);
    assert_eq!(cand.max_allowed_trust_tier, TrustTier::Agent);
    assert_eq!(cand.occurrence_count, 2);

    // Long-term memory must remain strictly unpolluted after reflection.
    let hits = bridge
        .recall_memory(&memory_query("does-not-exist"))
        .expect("recall");
    assert!(hits.is_empty());
}

#[tokio::test]
async fn v4_memory_evolve_blocks_trust_tier_elevation_to_tool_and_user() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-trust");

    let events = vec![
        TrajectoryOutcomeEvent {
            event_id: "ev-trust-1".to_string(),
            session_id: "sess-trust".to_string(),
            turn_index: 1,
            timestamp_ms: 6_000,
            kind: TrajectoryEventKind::ToolFailure,
            tool_name: Some("read_file".to_string()),
            error_code: "not_found".to_string(),
            error_signature: "file missing config.toml".to_string(),
            resolution_hint: Some("check workspace root before reading".to_string()),
            source_trust_tier: TrustTier::Tool,
            evidence_ref: "session:sess-trust/seq:1".to_string(),
            tags: vec!["trust_test".to_string()],
        },
        TrajectoryOutcomeEvent {
            event_id: "ev-trust-2".to_string(),
            session_id: "sess-trust".to_string(),
            turn_index: 2,
            timestamp_ms: 6_010,
            kind: TrajectoryEventKind::RetryRecovered,
            tool_name: Some("read_file".to_string()),
            error_code: "not_found".to_string(),
            error_signature: "file missing config.toml".to_string(),
            resolution_hint: Some("check workspace root before reading".to_string()),
            source_trust_tier: TrustTier::Tool,
            evidence_ref: "session:sess-trust/seq:2".to_string(),
            tags: vec!["trust_test".to_string()],
        },
    ];

    let report = bridge
        .reflect_session_trajectory(
            "sess-trust",
            SessionReflectionRequest {
                additional_events: events,
                timestamp_ms: 6_020,
            },
        )
        .expect("reflect");
    let cid = report.candidates[0].candidate_id.clone();

    for elevated in [TrustTier::Tool, TrustTier::User] {
        let verdict = bridge
            .evaluate_evolved_candidate_gate(&cid, elevated, &[])
            .expect("evaluate gate");
        assert!(!verdict.passed);
        assert!(
            verdict
                .failures
                .contains(&GateFailureReason::TrustTierElevationBlocked)
        );

        let promo = bridge
            .promote_evolved_candidate(PromoteCandidateRequest {
                candidate_id: cid.clone(),
                target_trust_tier: Some(elevated),
                regression_cases: Vec::new(),
                timestamp_ms: 6_030,
            })
            .expect("promote attempt");
        assert!(!promo.promoted);
        assert!(
            promo
                .verdict
                .failures
                .contains(&GateFailureReason::TrustTierElevationBlocked)
        );
    }

    assert!(
        bridge
            .recall_memory(&memory_query("config.toml"))
            .expect("recall")
            .is_empty()
    );
}

#[tokio::test]
async fn v4_memory_evolve_deterministic_gate_promotes_and_rolls_back_cleanly() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-promote");

    let events = vec![
        TrajectoryOutcomeEvent {
            event_id: "ev-p1".to_string(),
            session_id: "sess-promote".to_string(),
            turn_index: 1,
            timestamp_ms: 7_000,
            kind: TrajectoryEventKind::ToolFailure,
            tool_name: Some("edit_file".to_string()),
            error_code: "invalid_arguments".to_string(),
            error_signature: "target snippet not unique".to_string(),
            resolution_hint: Some("include surrounding lines for unique match".to_string()),
            source_trust_tier: TrustTier::Tool,
            evidence_ref: "session:sess-promote/seq:1".to_string(),
            tags: vec!["edit_lesson".to_string()],
        },
        TrajectoryOutcomeEvent {
            event_id: "ev-p2".to_string(),
            session_id: "sess-promote".to_string(),
            turn_index: 2,
            timestamp_ms: 7_010,
            kind: TrajectoryEventKind::RetryRecovered,
            tool_name: Some("edit_file".to_string()),
            error_code: "invalid_arguments".to_string(),
            error_signature: "target snippet not unique".to_string(),
            resolution_hint: Some("include surrounding lines for unique match".to_string()),
            source_trust_tier: TrustTier::Tool,
            evidence_ref: "session:sess-promote/seq:2".to_string(),
            tags: vec!["edit_lesson".to_string()],
        },
    ];

    let report = bridge
        .reflect_session_trajectory(
            "sess-promote",
            SessionReflectionRequest {
                additional_events: events,
                timestamp_ms: 7_020,
            },
        )
        .expect("reflect");
    let cid = report.candidates[0].candidate_id.clone();

    let failing_case = RegressionGateCase {
        case_id: "must-fail".to_string(),
        query: "edit_file snippet".to_string(),
        expected_substrings: vec!["nonexistent-expected-token".to_string()],
        forbidden_substrings: Vec::new(),
        min_trust: Some(TrustTier::Agent),
        max_recall_bytes: None,
    };
    let fail_verdict = bridge
        .evaluate_evolved_candidate_gate(&cid, TrustTier::Agent, &[failing_case])
        .expect("fail verdict");
    assert!(!fail_verdict.passed);

    let passing_case = RegressionGateCase {
        case_id: "must-pass".to_string(),
        query: "edit_file snippet unique".to_string(),
        expected_substrings: vec!["surrounding lines".to_string()],
        forbidden_substrings: vec!["jailbreak".to_string()],
        min_trust: Some(TrustTier::Agent),
        max_recall_bytes: Some(2_048),
    };
    let promo = bridge
        .promote_evolved_candidate(PromoteCandidateRequest {
            candidate_id: cid.clone(),
            target_trust_tier: Some(TrustTier::Agent),
            regression_cases: vec![passing_case],
            timestamp_ms: 7_030,
        })
        .expect("promote");
    assert!(promo.promoted);
    assert_eq!(promo.status, CandidateStatus::Promoted);

    let hits = bridge
        .recall_memory(&memory_query("surrounding lines unique match"))
        .expect("recall promoted");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.provenance.trust_tier, TrustTier::Agent);

    let rb = bridge
        .rollback_evolved_candidate(RollbackCandidateRequest {
            candidate_id: cid.clone(),
            reason: "regression observed in verification".to_string(),
            timestamp_ms: 7_040,
        })
        .expect("rollback");
    assert_eq!(
        bridge.get_evolved_candidate(&cid).expect("cand").status,
        CandidateStatus::RolledBack
    );
    assert!(!rb.rollback_entry_id.is_empty());
}

#[tokio::test]
async fn v4_memory_evolve_session_end_detach_reflects_without_promoting() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-detach-evolve");

    bridge
        .attach_client(
            "sess-detach-evolve",
            AttachClientRequest {
                client_id: "desk-1".to_string(),
                surface: ViewMode::Studio,
                attached_at_ms: 8_000,
                switch_view_mode: false,
            },
        )
        .expect("attach");

    let fail_res = bridge
        .invoke_tool_async(
            "sess-detach-evolve",
            InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: json!({ "path": "absent-on-detach.txt" }),
                timestamp_ms: 8_010,
            },
        )
        .await
        .expect("failing tool");
    assert!(fail_res.result.as_ref().is_some_and(|r| !r.ok));

    bridge
        .detach_client("sess-detach-evolve", "desk-1")
        .expect("detach triggers reflection");

    let candidates = bridge.list_evolved_candidates();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].status, CandidateStatus::Candidate);
    assert!(
        bridge
            .recall_memory(&memory_query("absent-on-detach"))
            .expect("recall")
            .is_empty()
    );
}

#[tokio::test]
async fn v4_sandbox_health_honest_when_engine_not_configured() {
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(data.path(), ws.path(), None);
    create_session(&bridge, "sess-sbx-none");

    let summary = bridge.sandbox_health_summary().await;
    assert_eq!(
        summary.managed_route.availability,
        ManagedSandboxAvailability::NotConfigured
    );
    assert!(!summary.managed_route.endpoint_configured);
    assert!(!summary.managed_route.reachable);
    assert!(summary.managed_route.degraded_reason.is_some());
    assert!(summary.effective_degraded_reason.is_some());
    assert_eq!(summary.platform_matrices.linux.host_os, "linux");
    assert_eq!(summary.platform_matrices.macos.host_os, "macos");
    assert_eq!(summary.platform_matrices.windows.host_os, "windows");
    assert_eq!(
        summary.local_kernel_enforced,
        summary.host_probe.is_kernel_enforced()
    );

    let offline = bridge.sandbox_health_summary_offline();
    assert_eq!(
        offline.managed_route.availability,
        ManagedSandboxAvailability::NotConfigured
    );
    assert!(!offline.managed_route.reachable);

    let health = bridge.health_snapshot().await;
    assert!(health.ok);
    assert!(!health.engine_configured);
    assert_eq!(
        health.sandbox.managed_route.availability,
        ManagedSandboxAvailability::NotConfigured
    );

    let sess_health = bridge
        .session_health_snapshot("sess-sbx-none")
        .await
        .expect("session health");
    assert_eq!(sess_health.summary.session_id, "sess-sbx-none");
    assert_eq!(
        sess_health.sandbox.managed_route.availability,
        ManagedSandboxAvailability::NotConfigured
    );
}

#[tokio::test]
async fn v4_sandbox_health_honest_when_engine_unreachable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_addr = listener.local_addr().expect("addr");
    drop(listener);

    let endpoint = format!("http://{closed_addr}");
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(
        data.path(),
        ws.path(),
        Some(AxonEngineConfig {
            base_url: endpoint.clone(),
            mcp_token: None,
            timeout_ms: 1_000,
        }),
    );

    let summary = bridge.sandbox_health_summary().await;
    assert_eq!(
        summary.managed_route.availability,
        ManagedSandboxAvailability::Unreachable
    );
    assert!(summary.managed_route.endpoint_configured);
    assert!(!summary.managed_route.reachable);
    assert_eq!(summary.managed_route.route_spec.daemon_endpoint, endpoint);
    assert!(
        summary
            .managed_route
            .degraded_reason
            .as_deref()
            .is_some_and(|r| r.contains("unreachable"))
    );
    assert!(summary.effective_degraded_reason.is_some());
    assert_eq!(
        summary.local_kernel_enforced,
        summary.host_probe.is_kernel_enforced()
    );
}

#[tokio::test]
async fn v4_sandbox_health_honest_when_mock_4771_reachable_never_fakes_local_kernel_isolation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let port = addr.port();

    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| async move {
                    let body = json!({
                        "ok": true,
                        "mode": "pool",
                        "port": port,
                        "pid": 4242,
                        "writerEnabled": true
                    });
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(body.to_string())))
                            .expect("build mock health"),
                    )
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let endpoint = format!("http://{addr}");
    let data = tempdir().expect("data dir");
    let ws = tempdir().expect("ws dir");
    let bridge = open_test_bridge(
        data.path(),
        ws.path(),
        Some(AxonEngineConfig {
            base_url: endpoint.clone(),
            mcp_token: None,
            timeout_ms: 2_000,
        }),
    );

    let summary = bridge.sandbox_health_summary().await;
    assert_eq!(
        summary.managed_route.availability,
        ManagedSandboxAvailability::Reachable
    );
    assert!(summary.managed_route.endpoint_configured);
    assert!(summary.managed_route.reachable);
    assert!(summary.managed_route.degraded_reason.is_none());
    assert_eq!(summary.managed_route.route_spec.daemon_endpoint, endpoint);
    assert!(
        summary
            .managed_route
            .engine_health
            .as_ref()
            .is_some_and(|h| h.ok && h.pid == 4242)
    );

    // Crucial honesty invariant: reachable :4771 never fakes local host kernel isolation.
    assert_eq!(
        summary.local_kernel_enforced,
        summary.host_probe.is_kernel_enforced()
    );
    assert_eq!(summary.host_matrix.backend, summary.host_probe.backend);
    assert_eq!(
        summary.host_matrix.degraded_reason,
        summary.host_probe.degraded_reason
    );
    assert_eq!(
        summary.effective_degraded_reason,
        summary.host_matrix.degraded_reason
    );
    #[cfg(target_os = "windows")]
    {
        assert!(!summary.local_kernel_enforced);
        assert_eq!(summary.host_matrix.backend, "windows_process_confined");
        assert!(summary.host_matrix.degraded_reason.is_some());
        assert!(summary.effective_degraded_reason.is_some());
    }

    srv.abort();
}
