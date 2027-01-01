use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_memory::{MemoryQuery, MemoryScope};
use axon_protocol::{ConfirmedWatermark, SessionMode, TrustTier};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use soma_core::{
    ApprovalScope, AttachClientRequest, AxonEngineStatus, BridgeConfig, BridgeEvent,
    BridgeServerConfig, CreateSessionRequest, ModelTier, PlanReviewItem, PlanReviewStatus,
    SessionBridge, SessionSummary, SubmitTurnRequest, ViewMode, WriteMemoryRequest,
    start_bridge_server,
};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::time::timeout;
use uuid::Uuid;

use crate::{
    AppState, BridgeHttpClient, FeedKind, MAX_FEED_ENTRIES, SlashCommand, TuiError,
    parse_engine_jobs, render,
};

fn sample_buffer_text(width: u16, height: u16, state: &AppState) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal.draw(|f| render(f, state)).expect("render");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn slash_command_parser_handles_all_commands() {
    assert_eq!(SlashCommand::parse("   "), None);
    assert_eq!(
        SlashCommand::parse("hello world"),
        Some(SlashCommand::SendTurn("hello world".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/new sess-2"),
        Some(SlashCommand::NewSession("sess-2".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/mode studio"),
        Some(SlashCommand::SwitchMode(ViewMode::Studio))
    );
    assert_eq!(
        SlashCommand::parse("/mode geek"),
        Some(SlashCommand::SwitchMode(ViewMode::GeekTui))
    );
    assert_eq!(
        SlashCommand::parse("/mode tui"),
        Some(SlashCommand::SwitchMode(ViewMode::NativeTui))
    );
    assert_eq!(
        SlashCommand::parse("/dispatch check repo"),
        Some(SlashCommand::Dispatch("check repo".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/engine"),
        Some(SlashCommand::EngineRefresh)
    );
    assert_eq!(
        SlashCommand::parse("/mem arch pure rust"),
        Some(SlashCommand::WriteMemory {
            topic: "arch".to_string(),
            content: "pure rust".to_string()
        })
    );
    assert_eq!(
        SlashCommand::parse("/recall handoff"),
        Some(SlashCommand::RecallMemory("handoff".to_string()))
    );
    assert_eq!(SlashCommand::parse("/audit"), Some(SlashCommand::Audit));
    assert_eq!(SlashCommand::parse("/quit"), Some(SlashCommand::Quit));
    assert_eq!(SlashCommand::parse("/unknown"), Some(SlashCommand::Help));
}

#[test]
fn app_state_applies_live_bridge_events_and_cycles_view_mode() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    state.active_session = Some(SessionSummary {
        session_id: "s1".to_string(),
        model_id: "m".to_string(),
        provider_id: "p".to_string(),
        mode: SessionMode::ColdStart,
        view_mode: ViewMode::NativeTui,
        permission_mode: soma_core::PermissionMode::SafeAuto,
        permission_customized: false,
        model_tier: ModelTier::Executor,
        last_seq: 1,
        turn_count: 0,
        confirmed_watermark: None,
        attached_clients: Vec::new(),
        title: None,
        workspace_root: None,
    });
    assert_eq!(state.next_view_mode(), ViewMode::Studio);

    state.apply_bridge_event(BridgeEvent::ViewModeSwitched {
        session_id: "s1".to_string(),
        view_mode: ViewMode::Studio,
    });
    assert_eq!(
        state.active_session.as_ref().unwrap().view_mode,
        ViewMode::Studio
    );
    assert_eq!(state.next_view_mode(), ViewMode::NativeTui);

    state.apply_bridge_event(BridgeEvent::ViewModeSwitched {
        session_id: "s1".to_string(),
        view_mode: ViewMode::NativeTui,
    });
    assert_eq!(state.next_view_mode(), ViewMode::Studio);

    state.apply_bridge_event(BridgeEvent::PromptPlanned {
        session_id: "s1".to_string(),
        turn_index: 1,
        plan_id: Uuid::new_v4(),
        prefix_sha256: "abcdef1234567890".to_string(),
        prefix_bytes: 512,
        compacted: true,
        folded_segments: 3,
    });
    state.apply_bridge_event(BridgeEvent::EngineDispatched {
        session_id: "s1".to_string(),
        job_id: "job_42".to_string(),
        role: "readonly".to_string(),
        max_cost_tier: "free_pool".to_string(),
    });
    assert!(state.feed.iter().any(|e| e.kind == FeedKind::Plan));
    assert!(state.feed.iter().any(|e| e.body.contains("job_42")));
}

#[test]
fn ui_renders_header_sidebar_feed_and_compact_layout_without_panic() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    let summary = SessionSummary {
        session_id: "demo-1".to_string(),
        model_id: "m".to_string(),
        provider_id: "axon-rs".to_string(),
        mode: SessionMode::WarmSession,
        view_mode: ViewMode::NativeTui,
        permission_mode: soma_core::PermissionMode::SafeAuto,
        permission_customized: false,
        model_tier: ModelTier::Executor,
        last_seq: 4,
        turn_count: 2,
        confirmed_watermark: Some(ConfirmedWatermark {
            turn_index: 2,
            prefix_sha256: "deadbeefcafebabe".to_string(),
            confirmed_segment_count: 2,
        }),
        attached_clients: Vec::new(),
        title: None,
        workspace_root: None,
    };
    state.sessions.push(summary.clone());
    state.active_session = Some(summary);
    state.engine_status = Some(AxonEngineStatus {
        ok: true,
        mode: "rust_daemon".to_string(),
        port: 4771,
        pid: 1234,
        writer_enabled: true,
        active_jobs: 1,
        running_jobs: 1,
        queued_jobs: 0,
        active_missions: 0,
        free_readonly_idle: 11,
        free_writer_idle: 11,
        healthy_free_writer_idle: 11,
        pool: serde_json::Value::Null,
    });
    state.push_feed(
        FeedKind::Assistant,
        "ASSISTANT",
        "Ready for dual-mode handoff",
    );

    let text = sample_buffer_text(120, 36, &state);
    assert!(text.contains("SOMA"));
    assert!(text.contains("demo-1"));
    assert!(text.contains("4771 ONLINE"));
    assert!(text.contains("deadbeef"));
    assert!(text.contains("Sessions"));
    assert!(text.contains("Ready for dual-mode handoff"));

    state.show_sidebar = false;
    let compact = sample_buffer_text(80, 24, &state);
    assert!(compact.contains("SOMA"));
}

#[test]
fn non_loopback_bridge_url_rejected() {
    let err = BridgeHttpClient::new("http://203.0.113.9:4780").unwrap_err();
    assert!(matches!(err, TuiError::InvalidUrl(_)));
    let bad_scheme = BridgeHttpClient::new("https://127.0.0.1:4780").unwrap_err();
    assert!(matches!(bad_scheme, TuiError::InvalidUrl(_)));
}

#[tokio::test]
async fn client_roundtrip_and_live_sse_against_soma_core() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let client = BridgeHttpClient::new(&handle.base_url()).unwrap();

    let created = client
        .create_session(&CreateSessionRequest {
            session_id: "tui-e2e".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .await
        .unwrap();
    assert_eq!(created.session_id, "tui-e2e");

    let detail = client
        .attach_client(
            "tui-e2e",
            &AttachClientRequest {
                client_id: "tui-test".to_string(),
                surface: ViewMode::NativeTui,
                attached_at_ms: 2,
                switch_view_mode: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(detail.summary.view_mode, ViewMode::NativeTui);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let sse = client.spawn_sse_listener("tui-e2e".to_string(), tx);
    tokio::time::sleep(Duration::from_millis(30)).await;

    let switched = client
        .switch_view_mode("tui-e2e", ViewMode::GeekTui)
        .await
        .unwrap();
    assert_eq!(switched.view_mode, ViewMode::GeekTui);

    let ev = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("sse timeout")
        .expect("sse event");
    assert_eq!(
        ev,
        BridgeEvent::ViewModeSwitched {
            session_id: "tui-e2e".to_string(),
            view_mode: ViewMode::GeekTui,
        }
    );

    let dry = client
        .submit_turn(
            "tui-e2e",
            &SubmitTurnRequest {
                content: "check plan".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: true,
                stream: false,
                timestamp_ms: 3,
                max_tool_rounds: None,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(dry.output_text.is_none());

    client
        .write_memory(&WriteMemoryRequest {
            entry_id: "mem-tui-1".to_string(),
            topic: "tui".to_string(),
            scope: MemoryScope::Project,
            content: "ratatui surface verified".to_string(),
            source: "test".to_string(),
            session_id: Some("tui-e2e".to_string()),
            recorded_at_ms: 4,
            trust_tier: TrustTier::User,
            verified: true,
            tags: vec!["ui".to_string()],
        })
        .await
        .unwrap();
    let hits = client
        .recall_memory(&MemoryQuery {
            query: "ratatui".to_string(),
            scope: None,
            tags: Vec::new(),
            min_trust: None,
            include_superseded: false,
            limit: 5,
            max_total_bytes: None,
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);

    let audit = client.export_audit("tui-e2e").await.unwrap();
    assert_eq!(audit.session_id, "tui-e2e");

    sse.abort();
    handle.shutdown();
}

#[test]
fn turn_delta_coalesces_into_single_streaming_entry_and_respects_feed_cap() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    state.apply_bridge_event(BridgeEvent::TurnDelta {
        session_id: "s1".to_string(),
        turn_index: 1,
        delta: "Hello ".to_string(),
    });
    state.apply_bridge_event(BridgeEvent::TurnDelta {
        session_id: "s1".to_string(),
        turn_index: 1,
        delta: "streaming!".to_string(),
    });
    let stream_entries: Vec<_> = state
        .feed
        .iter()
        .filter(|e| e.kind == FeedKind::Assistant)
        .collect();
    assert_eq!(stream_entries.len(), 1);
    assert_eq!(stream_entries[0].body, "Hello streaming!");

    state.apply_bridge_event(BridgeEvent::TurnCompleted {
        session_id: "s1".to_string(),
        turn_index: 1,
        output_text: "Hello streaming!".to_string(),
        usage: axon_protocol::ProviderUsageReceipt {
            total_input_tokens: None,
            cached_input_tokens: None,
            uncached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: None,
            provenance: axon_protocol::UsageProvenance::SimulatedMockServer,
            raw_source: None,
        },
        confirmed_watermark: ConfirmedWatermark {
            turn_index: 1,
            prefix_sha256: "abcdef01".to_string(),
            confirmed_segment_count: 1,
        },
    });
    assert_eq!(
        state
            .feed
            .iter()
            .filter(|e| e.kind == FeedKind::Assistant)
            .count(),
        1
    );

    for i in 0..(MAX_FEED_ENTRIES + 25) {
        state.push_feed(FeedKind::System, format!("T{i}"), "line");
    }
    assert_eq!(state.feed.len(), MAX_FEED_ENTRIES);
}

#[test]
fn slash_commands_parse_switch_live_jobs_and_gateway() {
    assert_eq!(
        SlashCommand::parse("/switch s2"),
        Some(SlashCommand::SwitchSession("s2".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/live explain cache"),
        Some(SlashCommand::LiveTurn("explain cache".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/jobs"),
        Some(SlashCommand::JobsRefresh)
    );
    assert_eq!(
        SlashCommand::parse("/gateway"),
        Some(SlashCommand::GatewayInfo)
    );
}

#[test]
fn parse_engine_jobs_reads_active_and_recent_and_renders_in_sidebar() {
    let payload = serde_json::json!({
        "active": [{ "jobId": "job_active_001", "status": "running", "role": "writer" }],
        "recent": [{ "jobId": "job_recent_002", "status": "completed", "role": "readonly" }]
    });
    let jobs = parse_engine_jobs(&payload);
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].job_id, "job_active_001");
    assert_eq!(jobs[1].status, "completed");

    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    state.engine_jobs = jobs;
    let rendered = sample_buffer_text(120, 36, &state);
    assert!(rendered.contains("4771 Jobs"));
    assert!(rendered.contains("job_active_001"));
    assert!(rendered.contains("running"));
    assert!(rendered.contains("completed"));
}

#[test]
fn approval_sse_lifecycle_and_header_pending_badge() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    let approval = soma_core::PendingToolApproval {
        approval_id: "appr_99".to_string(),
        session_id: "s1".to_string(),
        call: axon_protocol::ToolCallRequest {
            call_id: "call_99".to_string(),
            tool_name: "write_file".to_string(),
            arguments: serde_json::json!({"path": "a.txt", "content": "hi"}),
            access_mode: axon_protocol::ToolAccessMode::Mutating,
            timeout_ms: None,
        },
        reason: "mutating tool requires approval".to_string(),
        summary: "write_file(a.txt)".to_string(),
        unified_diff: Some("--- a/a.txt\n+++ b/a.txt\n+hi".to_string()),
        created_at_ms: 1,
        origin_from_llm: false,
        wrapper_tool_name: None,
        persist_rule_blocked_reason: None,
        persist_rule_preview: None,
    };
    state.apply_bridge_event(BridgeEvent::ApprovalRequested {
        session_id: "s1".to_string(),
        approval,
    });
    assert_eq!(state.pending_approvals.len(), 1);
    let rendered = sample_buffer_text(120, 36, &state);
    assert!(rendered.contains("PEND: 1"));
    assert!(rendered.contains("+hi"));

    state.apply_bridge_event(BridgeEvent::ApprovalResolved {
        session_id: "s1".to_string(),
        approval_id: "appr_99".to_string(),
        approved: true,
        scope: ApprovalScope::Once,
        reason: None,
    });
    assert!(state.pending_approvals.is_empty());

    assert_eq!(SlashCommand::parse("/tools"), Some(SlashCommand::ToolsList));
    assert_eq!(
        SlashCommand::parse("/ls src"),
        Some(SlashCommand::ListFiles(Some("src".to_string())))
    );
    assert_eq!(
        SlashCommand::parse("/read a.txt"),
        Some(SlashCommand::ReadFile("a.txt".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/ext"),
        Some(SlashCommand::ExtensionsList)
    );
    assert_eq!(
        SlashCommand::parse("/ext on rust-review-helper"),
        Some(SlashCommand::ExtensionToggle {
            id: "rust-review-helper".to_string(),
            enabled: true
        })
    );
    assert_eq!(
        SlashCommand::parse("/ext off rust-review-helper"),
        Some(SlashCommand::ExtensionToggle {
            id: "rust-review-helper".to_string(),
            enabled: false
        })
    );
    assert_eq!(
        SlashCommand::parse("/ext restart py-demo"),
        Some(SlashCommand::ExtensionRestart("py-demo".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/grep needle"),
        Some(SlashCommand::SearchText("needle".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/approve"),
        Some(SlashCommand::Approve(None))
    );
    assert_eq!(
        SlashCommand::parse("/reject appr_1"),
        Some(SlashCommand::Reject(Some("appr_1".to_string())))
    );
}

#[test]
fn side_by_side_diff_renders_two_columns_wide_and_unified_narrow() {
    let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -10,3 +10,3 @@\n fn greet() {\n-    println!(\"old\");\n+    println!(\"new\");\n }\n";
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    state.push_feed_with_diff(
        FeedKind::Engine,
        "APPROVAL DIFF",
        "Check both columns",
        Some(diff.to_string()),
    );

    let wide = sample_buffer_text(120, 36, &state);
    assert!(wide.contains("Old"));
    assert!(wide.contains("New"));
    assert!(wide.contains("│"));
    assert!(wide.contains("11 -"));
    assert!(wide.contains("11 +"));

    let narrow = sample_buffer_text(80, 24, &state);
    assert!(narrow.contains("--- a/src/lib.rs"));
    assert!(narrow.contains("-    println!(\"old\");"));
    assert!(narrow.contains("+    println!(\"new\");"));
    assert!(!narrow.contains("Old                                │ New"));
}

#[test]
fn telemetry_cache_hit_rate_is_honest_and_tracks_live_streaming_speed() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    assert_eq!(state.telemetry.cache_hit_label(), "Cache: n/a");
    assert_eq!(state.telemetry.token_summary_label(), "Tok: n/a");
    assert_eq!(state.telemetry.speed_label(), "Idle");

    state.apply_bridge_event(BridgeEvent::PromptPlanned {
        session_id: "s1".to_string(),
        turn_index: 1,
        plan_id: Uuid::new_v4(),
        prefix_sha256: "1234567890abcdef".to_string(),
        prefix_bytes: 16_384,
        compacted: true,
        folded_segments: 4,
    });
    assert_eq!(state.telemetry.prefix_bytes, 16_384);
    assert!(state.telemetry.compacted);
    assert_eq!(state.telemetry.folded_segments, 4);

    state.apply_bridge_event(BridgeEvent::TurnDelta {
        session_id: "s1".to_string(),
        turn_index: 1,
        delta: "Streaming tokens...".to_string(),
    });
    assert!(state.telemetry.is_streaming);
    assert!(state.telemetry.speed_label().starts_with("Live: "));

    state.apply_bridge_event(BridgeEvent::TurnCompleted {
        session_id: "s1".to_string(),
        turn_index: 1,
        output_text: "Streaming tokens...".to_string(),
        usage: axon_protocol::ProviderUsageReceipt {
            total_input_tokens: Some(200),
            cached_input_tokens: Some(150),
            uncached_input_tokens: Some(50),
            cache_creation_input_tokens: None,
            output_tokens: Some(40),
            provenance: axon_protocol::UsageProvenance::RealProviderReceipt,
            raw_source: Some("real-test".to_string()),
        },
        confirmed_watermark: ConfirmedWatermark {
            turn_index: 1,
            prefix_sha256: "12345678".to_string(),
            confirmed_segment_count: 2,
        },
    });
    assert!(!state.telemetry.is_streaming);
    assert!(state.telemetry.speed_label().starts_with("Last: "));
    assert_eq!(state.telemetry.cache_hit_label(), "Cache: 75.0% (real)");
    assert_eq!(state.telemetry.token_summary_label(), "Tok: 200/40");
    assert_eq!(state.real_billed_receipts, 1);

    // Missing cached_input_tokens or EstimatedUnavailable MUST remain Cache: n/a.
    state.apply_bridge_event(BridgeEvent::TurnCompleted {
        session_id: "s1".to_string(),
        turn_index: 2,
        output_text: "No receipt".to_string(),
        usage: axon_protocol::ProviderUsageReceipt {
            total_input_tokens: Some(100),
            cached_input_tokens: None,
            uncached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: Some(10),
            provenance: axon_protocol::UsageProvenance::SimulatedMockServer,
            raw_source: None,
        },
        confirmed_watermark: ConfirmedWatermark {
            turn_index: 2,
            prefix_sha256: "12345678".to_string(),
            confirmed_segment_count: 2,
        },
    });
    assert_eq!(state.telemetry.cache_hit_label(), "Cache: n/a");
    assert_eq!(state.simulated_receipts, 1);

    state.apply_bridge_event(BridgeEvent::TurnCompleted {
        session_id: "s1".to_string(),
        turn_index: 3,
        output_text: "Estimated".to_string(),
        usage: axon_protocol::ProviderUsageReceipt {
            total_input_tokens: Some(100),
            cached_input_tokens: Some(80),
            uncached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: Some(20),
            provenance: axon_protocol::UsageProvenance::EstimatedUnavailable,
            raw_source: None,
        },
        confirmed_watermark: ConfirmedWatermark {
            turn_index: 3,
            prefix_sha256: "12345678".to_string(),
            confirmed_segment_count: 2,
        },
    });
    assert_eq!(state.telemetry.cache_hit_label(), "Cache: n/a");
    assert_eq!(state.telemetry.token_summary_label(), "Tok: n/a");
    assert_eq!(state.telemetry.context_gauge_bar(8).chars().count(), 8);
}

#[test]
fn at_file_ref_parsing_truncation_and_tab_completion() {
    let refs = crate::parse_at_file_refs(
        "inspect @src/main.rs, @src/app.rs#L12-24 and @a.rs#L5 ignore user@example.com @bad.rs#L20-10",
    );
    assert_eq!(refs.len(), 3);
    assert_eq!(refs[0].path, "src/main.rs");
    assert_eq!(refs[0].start_line, None);
    assert_eq!(refs[1].path, "src/app.rs");
    assert_eq!(refs[1].start_line, Some(12));
    assert_eq!(refs[1].end_line, Some(24));
    assert_eq!(refs[2].path, "a.rs");
    assert_eq!(refs[2].start_line, Some(5));
    assert_eq!(refs[2].end_line, Some(5));

    // UTF-8 safe truncation > 4 KiB
    let large_utf8 = "中".repeat(2000); // 6000 bytes
    let (clipped, was_truncated) = crate::truncate_utf8_bytes(&large_utf8, crate::MAX_AT_REF_BYTES);
    assert!(was_truncated);
    assert!(clipped.len() <= crate::MAX_AT_REF_BYTES);
    assert!(std::str::from_utf8(clipped.as_bytes()).is_ok());

    // Tab completion cycling and reset on typing
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    state.workspace_files_cache = Some(vec![
        "src/app.rs".to_string(),
        "src/ui.rs".to_string(),
        "src/assets.rs".to_string(),
        "README.md".to_string(),
    ]);
    state.composer.set_text("check @src/a");
    assert!(state.complete_at_file());
    assert_eq!(state.input_text(), "check @src/app.rs");
    assert!(state.complete_at_file());
    assert_eq!(state.input_text(), "check @src/assets.rs");
    assert!(state.complete_at_file());
    assert_eq!(state.input_text(), "check @src/app.rs");

    state.handle_input_char(' ');
    assert!(crate::extract_trailing_at_fragment(state.input_text()).is_none());
    assert!(!state.complete_at_file());
}

#[tokio::test]
async fn bang_command_parses_and_routes_through_soma_core_approval_gate() {
    assert_eq!(
        SlashCommand::parse("!cargo --version"),
        Some(SlashCommand::RunCommand("cargo --version".to_string()))
    );
    assert_eq!(SlashCommand::parse("!   "), Some(SlashCommand::Help));

    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let client = BridgeHttpClient::new(&handle.base_url()).unwrap();
    client
        .create_session(&CreateSessionRequest {
            session_id: "bang-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .await
        .unwrap();

    let res = client
        .invoke_tool(
            "bang-s",
            &soma_core::InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({ "command": "echo should_wait_for_approval" }),
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(res.status, "approval_required");
    assert!(res.approval.is_some());
    assert!(res.result.is_none());

    handle.shutdown();
}

#[test]
fn doctor_report_formats_bridge_engine_gateway_tools_and_extensions() {
    assert_eq!(SlashCommand::parse("/doctor"), Some(SlashCommand::Doctor));

    let health = serde_json::json!({
        "ok": true,
        "version": "0.1.0",
        "protocol_version": "1.0.0",
        "active_sessions": 2
    });
    let engine = AxonEngineStatus {
        ok: true,
        mode: "rust_daemon".to_string(),
        port: 4771,
        pid: 4321,
        writer_enabled: true,
        active_jobs: 1,
        running_jobs: 1,
        queued_jobs: 0,
        active_missions: 0,
        free_readonly_idle: 4,
        free_writer_idle: 3,
        healthy_free_writer_idle: 3,
        pool: serde_json::Value::Null,
    };
    let gw = soma_core::GatewayStatusView {
        configured: true,
        provider_id: Some("openai".to_string()),
        endpoint_url: Some("http://127.0.0.1:11434".to_string()),
        default_model: Some("qwen3:8b".to_string()),
        api_format: Some(soma_core::GatewayApiFormat::OpenaiCompat),
        has_auth: true,
        api_key_env: None,
        expected_provenance: None,
        reasoning_effort: None,
        thinking_budget_tokens: None,
    };
    let tools: soma_core::ToolsOverview = serde_json::from_value(serde_json::json!({
        "workspace_root": "D:/repo",
        "tools": [
            {
                "name": "read_file",
                "summary": "Read",
                "access_mode": "read_only",
                "tags": []
            },
            {
                "name": "ext.demo.srv.ping",
                "summary": "Ping",
                "access_mode": "read_only",
                "tags": ["mcp"]
            }
        ]
    }))
    .unwrap();
    let exts = soma_core::ExtensionsOverview {
        contract_version: 1,
        supported_capabilities: vec!["skills.v1".to_string()],
        extensions_dir: "D:/repo/.soma/extensions".to_string(),
        extensions: vec![
            soma_core::ExtensionRecordView {
                id: "ok-ext".to_string(),
                name: "OK".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                manifest_version: Some(1),
                enabled: true,
                health: soma_core::ExtensionHealth::Active,
                required_capabilities: vec![],
                skills_count: 1,
                mcp_servers_count: 0,
                hooks_count: 0,
                ui_slots_count: 0,
                mcp_runtime_status: None,
                mcp_tools_count: 0,
                mcp_tools: vec![],
                theme_tokens: Default::default(),
                active_scope: None,
                diagnostic: None,
                source_dir: "x".to_string(),
            },
            soma_core::ExtensionRecordView {
                id: "bad-ext".to_string(),
                name: "Bad".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                manifest_version: Some(1),
                enabled: false,
                health: soma_core::ExtensionHealth::Degraded,
                required_capabilities: vec!["mcp.stdio.v1".to_string()],
                skills_count: 0,
                mcp_servers_count: 1,
                hooks_count: 0,
                ui_slots_count: 0,
                mcp_runtime_status: Some(soma_core::McpRuntimeStatus::Degraded),
                mcp_tools_count: 0,
                mcp_tools: vec![],
                theme_tokens: Default::default(),
                active_scope: None,
                diagnostic: Some("MCP handshake timeout".to_string()),
                source_dir: "y".to_string(),
            },
        ],
        active_routing_hints: vec![],
        active_theme_tokens: Default::default(),
        slot_epoch: 0,
        active_ui_slots: vec![],
    };

    let report =
        crate::format_doctor_report(Ok(&health), Ok(&engine), Ok(&gw), Ok(&tools), Ok(&exts));
    assert!(report.contains("Bridge:   OK"));
    assert!(report.contains("Engine:   ONLINE | :4771 pid=4321"));
    assert!(report.contains("Gateway:  LIVE"));
    assert!(report.contains("builtin=1, mcp=1"));
    assert!(report.contains("active=1"));
    assert!(report.contains("degraded=1"));
    assert!(report.contains("bad-ext"));
    assert!(report.contains("MCP handshake timeout"));
}

#[test]
fn sidebar_resize_bounds_and_four_panel_switching_with_extension_events() {
    assert_eq!(
        SlashCommand::parse("/panel ext"),
        Some(SlashCommand::SwitchPanel(crate::SidebarPanel::Extensions))
    );
    assert_eq!(
        SlashCommand::parse("/panel approvals"),
        Some(SlashCommand::SwitchPanel(crate::SidebarPanel::Approvals))
    );
    assert_eq!(
        SlashCommand::parse("/panel jobs"),
        Some(SlashCommand::SwitchPanel(crate::SidebarPanel::Jobs))
    );
    assert_eq!(
        SlashCommand::parse("/panel sessions"),
        Some(SlashCommand::SwitchPanel(crate::SidebarPanel::Sessions))
    );

    let mut state = AppState::new("http://127.0.0.1:4780", "tui-1");
    state.resize_sidebar(-100);
    assert_eq!(state.sidebar_width, crate::MIN_SIDEBAR_WIDTH);
    state.resize_sidebar(100);
    assert_eq!(state.sidebar_width, crate::MAX_SIDEBAR_WIDTH);

    state.apply_bridge_event(BridgeEvent::ExtensionStateChanged {
        session_id: "*".to_string(),
        extension_id: "ext-a".to_string(),
        enabled: true,
        status: "active".to_string(),
    });
    assert!(state.extensions_dirty);

    state.apply_extensions_overview(soma_core::ExtensionsOverview {
        contract_version: 1,
        supported_capabilities: vec![],
        extensions_dir: ".".to_string(),
        extensions: vec![
            soma_core::ExtensionRecordView {
                id: "ext-a".to_string(),
                name: "A".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                manifest_version: Some(1),
                enabled: true,
                health: soma_core::ExtensionHealth::Active,
                required_capabilities: vec![],
                skills_count: 1,
                mcp_servers_count: 1,
                hooks_count: 0,
                ui_slots_count: 0,
                mcp_runtime_status: Some(soma_core::McpRuntimeStatus::Running),
                mcp_tools_count: 2,
                mcp_tools: vec![],
                theme_tokens: Default::default(),
                active_scope: None,
                diagnostic: None,
                source_dir: "a".to_string(),
            },
            soma_core::ExtensionRecordView {
                id: "ext-b".to_string(),
                name: "B".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                manifest_version: Some(99),
                enabled: false,
                health: soma_core::ExtensionHealth::Incompatible,
                required_capabilities: vec![],
                skills_count: 0,
                mcp_servers_count: 0,
                hooks_count: 0,
                ui_slots_count: 0,
                mcp_runtime_status: None,
                mcp_tools_count: 0,
                mcp_tools: vec![],
                theme_tokens: Default::default(),
                active_scope: None,
                diagnostic: Some("major v99 unsupported".to_string()),
                source_dir: "b".to_string(),
            },
        ],
        active_routing_hints: vec![],
        active_theme_tokens: Default::default(),
        slot_epoch: 0,
        active_ui_slots: vec![],
    });
    assert!(!state.extensions_dirty);

    for panel in [
        crate::SidebarPanel::Sessions,
        crate::SidebarPanel::Approvals,
        crate::SidebarPanel::Jobs,
        crate::SidebarPanel::Extensions,
    ] {
        state.set_panel(panel);
        let wide = sample_buffer_text(120, 36, &state);
        assert!(wide.contains("1:Sess"));
        if panel == crate::SidebarPanel::Extensions {
            assert!(wide.contains("ext-a"));
            assert!(wide.contains("Active"));
            assert!(wide.contains("Incompatible"));
        }
        let narrow = sample_buffer_text(80, 24, &state);
        assert!(narrow.contains("SOMA"));
    }
}

#[test]
fn slash_commands_parse_compact_and_cache_economics() {
    assert_eq!(
        SlashCommand::parse("/compact"),
        Some(SlashCommand::Compact(None))
    );
    assert_eq!(
        SlashCommand::parse("/compact phase-a"),
        Some(SlashCommand::Compact(Some("phase-a".to_string())))
    );
    assert_eq!(
        SlashCommand::parse("/cache"),
        Some(SlashCommand::CacheEconomics)
    );
    assert_eq!(
        SlashCommand::parse("/economics"),
        Some(SlashCommand::CacheEconomics)
    );
}

#[test]
fn prefill_heartbeat_switches_to_streaming_and_renders_status() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-hb");
    state.apply_bridge_event(BridgeEvent::PrefillHeartbeat {
        session_id: "s1".to_string(),
        turn_index: 2,
        elapsed_secs: 12,
        estimated_context_tokens: 4500,
    });
    assert_eq!(
        state.telemetry.speed_label(),
        "Thinking... 12s · ~4500 tokens"
    );
    let hb_frame = sample_buffer_text(120, 36, &state);
    assert!(hb_frame.contains("Thinking... 12s"));
    assert!(hb_frame.contains("4500 tokens"));

    state.apply_bridge_event(BridgeEvent::TurnDelta {
        session_id: "s1".to_string(),
        turn_index: 2,
        delta: "hello".to_string(),
    });
    assert!(state.telemetry.prefill_heartbeat.is_none());
    assert!(state.telemetry.speed_label().starts_with("Live:"));
}

#[test]
fn diff_annotations_and_swarm_panel_distinguish_needs_human_vs_stopped() {
    let raw =
        "--- a/demo.rs\n+++ b/demo.rs\n@@ -1,2 +1,2 @@\n-let a = 1;\n+let a = 2;\n let b = 3;\n";
    let ann = soma_core::DiffAnnotation {
        id: "ann_1".to_string(),
        file_path: "demo.rs".to_string(),
        start_line: 1,
        end_line: 1,
        comment: "Handle overflow".to_string(),
        side: Some("new".to_string()),
        created_at_ms: 1,
    };
    let rendered =
        crate::render_diff_lines_with_annotations(raw, 120, 80, std::slice::from_ref(&ann));
    let joined: String = rendered
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("[NOTE L1: Handle overflow]"));

    let mut state = AppState::new("http://127.0.0.1:4780", "tui-sw");
    state.staged_annotations.push(ann);
    state.set_panel(crate::SidebarPanel::Jobs);
    state.apply_bridge_event(BridgeEvent::SwarmProjected {
        session_id: "*".to_string(),
        projection: soma_core::SwarmProjection {
            online: true,
            captured_at_ms: 100,
            effective_writer_concurrency: 18,
            effective_global_concurrency: 36,
            running_jobs: 1,
            queued_jobs: 0,
            free_writer_idle: 17,
            free_readonly_idle: 35,
            needs_human_count: 1,
            stopped_count: 1,
            slots: Vec::new(),
            workers: vec![
                soma_core::SwarmWorkerProjection {
                    job_id: "job_human_1".to_string(),
                    role: "writer".to_string(),
                    slot_id: Some("w1".to_string()),
                    state: soma_core::SwarmWorkerState::NeedsHuman,
                    block_reason: Some("approval needed".to_string()),
                    worktree_path: Some("C:/wt/human1".to_string()),
                    owned_files: vec!["demo.rs".to_string()],
                    diff_summary: Some("+10 -2 (1 files)".to_string()),
                    elapsed_ms: Some(1200),
                },
                soma_core::SwarmWorkerProjection {
                    job_id: "job_stop_1".to_string(),
                    role: "writer".to_string(),
                    slot_id: Some("w2".to_string()),
                    state: soma_core::SwarmWorkerState::Stopped,
                    block_reason: Some("user stopped".to_string()),
                    worktree_path: None,
                    owned_files: Vec::new(),
                    diff_summary: None,
                    elapsed_ms: None,
                },
            ],
        },
    });
    let frame = sample_buffer_text(120, 36, &state);
    assert!(frame.contains("NEEDS_HUMAN"));
    assert!(frame.contains("STOPPED"));
    assert!(frame.contains("C:/wt/human1"));
    assert!(frame.contains("+10 -2"));
}

#[test]
fn v2_review_and_delivery_slash_commands_parse() {
    assert_eq!(
        SlashCommand::parse("/note src/lib.rs:10-14 fix error handling"),
        Some(SlashCommand::AddNote {
            file_path: "src/lib.rs".to_string(),
            start_line: 10,
            end_line: 14,
            comment: "fix error handling".to_string(),
        })
    );
    assert_eq!(SlashCommand::parse("/notes"), Some(SlashCommand::ListNotes));
    assert_eq!(
        SlashCommand::parse("/notes-clear"),
        Some(SlashCommand::ClearNotes)
    );
    assert_eq!(
        SlashCommand::parse("/feed-notes keep minimal"),
        Some(SlashCommand::FeedNotes(Some("keep minimal".to_string())))
    );
    assert_eq!(
        SlashCommand::parse("/diff"),
        Some(SlashCommand::WorkspaceDiff)
    );
    assert_eq!(
        SlashCommand::parse("/apply C:/wt/a src/a.rs --confirm"),
        Some(SlashCommand::ApplyWorktree {
            worktree_path: "C:/wt/a".to_string(),
            owned_files: vec!["src/a.rs".to_string()],
            confirmed: true,
        })
    );
    assert_eq!(
        SlashCommand::parse("/commit feat: demo --confirm"),
        Some(SlashCommand::Commit {
            message: "feat: demo".to_string(),
            confirmed: true,
        })
    );
    assert_eq!(
        SlashCommand::parse("/pr-draft My PR"),
        Some(SlashCommand::PrDraft(Some("My PR".to_string())))
    );
    assert_eq!(
        SlashCommand::parse("/swarm"),
        Some(SlashCommand::SwarmRefresh)
    );
    assert_eq!(
        crate::SidebarPanel::parse("swarm"),
        Some(crate::SidebarPanel::Jobs)
    );
}

#[test]
fn v3_slash_commands_usage_panel_and_custom_expansion() {
    assert_eq!(
        SlashCommand::parse("/rewind cp_123"),
        Some(SlashCommand::Rewind {
            target: Some("cp_123".to_string()),
            preview: false,
        })
    );
    assert_eq!(
        SlashCommand::parse("/fork branch-a"),
        Some(SlashCommand::Fork("branch-a".to_string()))
    );
    assert_eq!(SlashCommand::parse("/usage"), Some(SlashCommand::Usage));
    assert_eq!(SlashCommand::parse("/skills"), Some(SlashCommand::Skills));
    assert_eq!(SlashCommand::parse("/rules"), Some(SlashCommand::Rules));
    assert_eq!(SlashCommand::parse("/bg"), Some(SlashCommand::BgList));
    assert_eq!(
        SlashCommand::parse("/bg stop proc-9"),
        Some(SlashCommand::BgStop("proc-9".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/attach shot.png"),
        Some(SlashCommand::Attach("shot.png".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/model gpt-4o-mini"),
        Some(SlashCommand::Model("gpt-4o-mini".to_string()))
    );
    assert_eq!(
        crate::SidebarPanel::parse("usage"),
        Some(crate::SidebarPanel::Usage)
    );

    let mut state = AppState::new("http://127.0.0.1:4780".to_string(), "s1".to_string());
    state.custom_commands = vec![soma_core::CustomCommandEntry {
        name: "review".to_string(),
        description: "Quick review".to_string(),
        scope: "workspace".to_string(),
        template: "Review this: $ARGUMENTS".to_string(),
        source_path: std::path::PathBuf::from(".soma/commands/review.md"),
    }];
    let expanded = state.expand_custom_slash("/review src/lib.rs");
    assert_eq!(
        expanded,
        Some(("review".to_string(), "Review this: src/lib.rs".to_string()))
    );

    state.apply_bridge_event(BridgeEvent::CallUsageRecorded {
        session_id: "s1".to_string(),
        record: soma_core::CallUsageRecord {
            call_id: "c1".to_string(),
            session_id: "s1".to_string(),
            turn_index: 1,
            round_index: 0,
            purpose: soma_core::CallUsagePurpose::Turn,
            provider_id: "mock".to_string(),
            model_id: "m-test".to_string(),
            api_format: "OpenaiCompat".to_string(),
            input_tokens: Some(100),
            cached_input_tokens: Some(40),
            cache_creation_tokens: None,
            output_tokens: Some(20),
            reasoning_tokens: Some(5),
            latency_ms: 42,
            provenance: axon_protocol::UsageProvenance::SimulatedMockServer,
            estimated_cost_usd: None,
            timestamp_ms: 1000,
        },
    });
    assert_eq!(state.usage_calls.len(), 1);
    state.active_panel = crate::SidebarPanel::Usage;

    let backend = ratatui::backend::TestBackend::new(100, 30);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, &state))
        .expect("render usage panel");
}

#[test]
fn setup_command_and_bilingual_standalone_guide_render_cleanly() {
    assert_eq!(SlashCommand::parse("/setup"), Some(SlashCommand::Setup));
    assert_eq!(
        SlashCommand::parse("/onboarding"),
        Some(SlashCommand::Setup)
    );

    let guide = crate::format_setup_guide(None, None);
    assert!(guide.contains("未配置"));
    assert!(guide.contains("Not configured"));
    assert!(guide.contains("独立单机模式"));
    assert!(guide.contains("Standalone"));
    assert!(guide.contains("OPENAI_API_KEY"));
    assert!(guide.contains("ANTHROPIC_API_KEY"));
    assert!(guide.contains("DEEPSEEK_API_KEY"));
    assert!(guide.contains("GEMINI_API_KEY"));
    assert!(guide.contains("/doctor"));

    let mut state = AppState::new("http://127.0.0.1:4780", "tui-setup");
    state.push_feed(FeedKind::System, "FIRST-RUN SETUP", guide);
    let narrow = sample_buffer_text(80, 24, &state);
    assert!(narrow.contains("STANDALONE"));
    assert!(narrow.contains("GW: /setup"));
    let wide = sample_buffer_text(120, 36, &state);
    assert!(wide.contains("FIRST-RUN SETUP"));
    assert!(wide.contains("OPENAI_API_KEY"));
}

#[test]
fn doctor_v3_displays_sandbox_degraded_reason_and_shortcuts_cheatsheet() {
    let health = serde_json::json!({
        "ok": true,
        "version": "0.1.0",
        "protocol_version": "1.0.0",
        "active_sessions": 1
    });
    let cfg = soma_core::ConfigResponseView {
        config: soma_core::SomaConfigV1::default(),
        source_report: soma_core::ConfigSourceReport::default(),
        sandbox_probe: soma_core::SandboxProbeReport {
            requested: soma_core::SandboxProfile::WorkspaceStrict,
            active: soma_core::SandboxProfile::WorkspaceStandard,
            backend: "process_confined".to_string(),
            degraded_reason: Some("bubblewrap missing".to_string()),
        },
    };
    let report = crate::format_doctor_report_v3(
        Ok(&health),
        Err("offline"),
        Err("unconfigured"),
        Err("none"),
        Err("none"),
        Ok(&cfg),
        Ok(&[]),
    );
    assert!(report.contains("DEGRADED"));
    assert!(report.contains("process_confined"));
    assert!(report.contains("workspace_standard"));
    assert!(report.contains("degraded_reason: bubblewrap missing"));
    assert!(report.contains("Keys:"));
}

#[test]
fn status_bar_and_header_highlight_degraded_sandbox_and_usage_provenance() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-w1");
    state.real_billed_receipts = 3;
    state.simulated_receipts = 2;
    state.sandbox_probe = Some(soma_core::SandboxProbeReport {
        requested: soma_core::SandboxProfile::WorkspaceStandard,
        active: soma_core::SandboxProfile::WorkspaceStandard,
        backend: "process_confined".to_string(),
        degraded_reason: Some("no kernel sandbox".to_string()),
    });

    let wide = sample_buffer_text(140, 36, &state);
    assert!(wide.contains("DEGRADED (Userspace)"));
    assert!(wide.contains("DEGRADED"));
    assert!(wide.contains("Real:3"));
    assert!(wide.contains("Mock:2"));

    let narrow = sample_buffer_text(80, 24, &state);
    assert!(narrow.contains("SOMA"));
    assert!(narrow.contains("Real:3"));
    assert!(narrow.contains("Mock:2"));
}

#[test]
fn keys_slash_command_parses_and_cheatsheet_lists_core_shortcuts() {
    assert_eq!(SlashCommand::parse("/keys"), Some(SlashCommand::Keys));
    assert_eq!(SlashCommand::parse("/shortcuts"), Some(SlashCommand::Keys));
    assert_eq!(
        crate::usage_provenance_badge(axon_protocol::UsageProvenance::RealProviderReceipt),
        "REAL"
    );
    assert_eq!(
        crate::usage_provenance_badge(axon_protocol::UsageProvenance::SimulatedMockServer),
        "MOCK"
    );
    let sheet = crate::KEYBOARD_SHORTCUTS_CHEATSHEET;
    for needle in ["Ctrl+B", "Alt+1..5", "Ctrl+T", "PgUp", "/doctor", "Esc"] {
        assert!(sheet.contains(needle), "cheatsheet missing {needle}");
    }
}

// ============================================================================
// W1-A Daily-Driver UX Leap Unit Tests (25+ tests)
// ============================================================================

#[test]
fn composer_utf8_cursor_movement_and_display_width() {
    let mut c = crate::InputComposer::new();
    c.insert_str("你好a🚀b");
    assert_eq!(c.cursor(), "你好a🚀b".len());
    assert_eq!(c.cursor_row_col(), (0, 2 + 2 + 1 + 2 + 1));

    c.move_left();
    assert_eq!(c.cursor(), "你好a🚀".len());
    c.move_left();
    assert_eq!(c.cursor(), "你好a".len());
    c.move_home();
    assert_eq!(c.cursor(), 0);
    assert_eq!(c.cursor_row_col(), (0, 0));
    c.move_right();
    assert_eq!(c.cursor(), "你".len());
    assert_eq!(c.cursor_row_col(), (0, 2));
    c.insert_char('!');
    assert_eq!(c.text(), "你!好a🚀b");
    c.move_end();
    assert_eq!(c.cursor(), c.text().len());
}

#[test]
fn composer_backspace_and_delete_forward_utf8_safe() {
    let mut c = crate::InputComposer::new();
    c.insert_str("αβγ");
    c.move_left();
    c.backspace();
    assert_eq!(c.text(), "αγ");
    c.delete_forward();
    assert_eq!(c.text(), "α");
    c.delete_forward();
    assert_eq!(c.text(), "α");
}

#[test]
fn composer_delete_prev_word_ctrl_w() {
    let mut c = crate::InputComposer::new();
    c.insert_str("hello  world   ");
    c.delete_prev_word();
    assert_eq!(c.text(), "hello  ");
    c.delete_prev_word();
    assert_eq!(c.text(), "");

    c.insert_str("line1\nline2");
    c.move_home();
    c.delete_prev_word();
    assert_eq!(c.text(), "line1line2");
}

#[test]
fn composer_delete_to_line_start_and_end() {
    let mut c = crate::InputComposer::new();
    c.insert_str("alpha beta\ngamma delta");
    c.move_home();
    for _ in 0..6 {
        c.move_right();
    }
    c.delete_to_line_start();
    assert_eq!(c.text(), "alpha beta\ndelta");
    c.move_home();
    c.delete_to_line_end();
    assert_eq!(c.text(), "alpha beta\n");
    c.move_left();
    c.delete_to_line_end();
    assert_eq!(c.text(), "alpha beta");
}

#[test]
fn composer_multiline_insert_and_vertical_cursor_navigation() {
    let mut c = crate::InputComposer::new();
    c.insert_str("first line");
    c.insert_newline();
    c.insert_str("hi");
    c.insert_newline();
    c.insert_str("third line");
    assert_eq!(c.line_count(), 3);
    assert_eq!(c.cursor_row_col(), (2, 10));

    assert!(c.move_up());
    assert_eq!(c.cursor_row_col(), (1, 2)); // clamped to "hi" length
    assert!(c.move_up());
    assert_eq!(c.cursor_row_col(), (0, 2));
    assert!(c.move_down());
    assert_eq!(c.cursor_row_col(), (1, 2));
    assert!(c.move_down());
    assert_eq!(c.cursor_row_col(), (2, 2));
}

#[test]
fn composer_paste_short_inline_does_not_submit_or_fold() {
    let mut c = crate::InputComposer::new();
    c.handle_paste("line1\r\nline2\rline3");
    assert_eq!(c.text(), "line1\nline2\nline3");
    assert!(c.pasted_blocks().is_empty());
    assert_eq!(c.line_count(), 3);
}

#[test]
fn composer_paste_long_folds_and_expands_on_submit() {
    let mut c = crate::InputComposer::new();
    let payload = (1..=12)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    c.insert_str("review: ");
    c.handle_paste(&payload);
    assert_eq!(c.pasted_blocks().len(), 1);
    assert!(c.text().contains("[Pasted 12 lines]"));
    let expected = (1..=12)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(c.expanded_text(), format!("review: {expected}"));
    let submitted = c.take_submission();
    assert_eq!(submitted, format!("review: {expected}"));
    assert!(c.is_empty());
    assert!(c.pasted_blocks().is_empty());
}

#[test]
fn composer_paste_duplicate_line_count_uses_unique_placeholder() {
    let mut c = crate::InputComposer::new();
    let p1 = "a\nb\nc\nd\ne";
    let p2 = "1\n2\n3\n4\n5";
    c.handle_paste(p1);
    c.insert_char(' ');
    c.handle_paste(p2);
    assert_eq!(c.pasted_blocks().len(), 2);
    let expanded = c.expanded_text();
    assert!(expanded.contains("a\nb\nc\nd\ne"));
    assert!(expanded.contains("1\n2\n3\n4\n5"));
}

#[test]
fn composer_history_navigation_preserves_draft_and_handles_multiline() {
    let mut c = crate::InputComposer::new();
    c.record_history("first cmd");
    c.record_history("second cmd");
    c.record_history("second cmd"); // dedup consecutive
    assert_eq!(c.history().len(), 2);

    c.insert_str("my draft");
    assert!(c.move_up());
    assert_eq!(c.text(), "second cmd");
    assert!(c.move_up());
    assert_eq!(c.text(), "first cmd");
    assert!(!c.move_up());
    assert!(c.move_down());
    assert_eq!(c.text(), "second cmd");
    assert!(c.move_down());
    assert_eq!(c.text(), "my draft");
    assert!(!c.move_down());
}

#[test]
fn composer_history_persists_cap_200_and_skips_secrets() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("tui_history.jsonl");
    let mut c = crate::InputComposer::with_history_path(path.clone());

    c.record_history("export DEEPSEEK_API_KEY=abc123");
    c.record_history("use sk-1234567890abcdef");
    c.record_history("Authorization: Bearer eyJ...");
    c.record_history("password=hunter2");
    assert!(c.history().is_empty());

    for i in 0..215 {
        c.record_history(&format!("prompt number {i}"));
    }
    assert_eq!(c.history().len(), crate::MAX_HISTORY_ENTRIES);
    assert_eq!(
        c.history().first().map(String::as_str),
        Some("prompt number 15")
    );
    assert_eq!(
        c.history().last().map(String::as_str),
        Some("prompt number 214")
    );

    let reloaded = crate::InputComposer::with_history_path(path);
    assert_eq!(reloaded.history().len(), crate::MAX_HISTORY_ENTRIES);
    assert_eq!(
        reloaded.history().first().map(String::as_str),
        Some("prompt number 15")
    );
    assert_eq!(
        reloaded.history().last().map(String::as_str),
        Some("prompt number 214")
    );
}

#[test]
fn secret_pattern_detector_catches_common_credentials() {
    assert!(crate::contains_secret_pattern("sk-proj-abc"));
    assert!(crate::contains_secret_pattern("OPENAI_API_KEY=foo"));
    assert!(crate::contains_secret_pattern("ghp_123456"));
    assert!(crate::contains_secret_pattern("mdcg1.secret"));
    assert!(crate::contains_secret_pattern("tk_live_xyz"));
    let pem_header = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    assert!(crate::contains_secret_pattern(&pem_header));
    assert!(!crate::contains_secret_pattern(
        "refactor apps/soma-tui/src/ui.rs"
    ));
}

#[test]
fn esc_state_machine_prioritizes_overlay_cancel_clear_and_double_esc_rewind() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-esc");
    let t0 = std::time::Instant::now();

    // 1. Closes floating palette first.
    state.handle_input_char('/');
    assert!(state.palette.is_some());
    assert_eq!(state.handle_esc(t0), crate::EscAction::ClosedOverlay);
    assert!(state.palette.is_none());
    assert!(!state.should_quit);

    // 2. Cancels running turn without quitting.
    state.is_turn_running = true;
    assert_eq!(state.handle_esc(t0), crate::EscAction::CancelTurn);
    assert!(!state.should_quit);
    state.is_turn_running = false;

    // 3. Clears non-empty input.
    assert!(!state.composer.is_empty());
    assert_eq!(state.handle_esc(t0), crate::EscAction::ClearedInput);
    assert!(state.composer.is_empty());
    assert!(!state.should_quit);

    // 4. First empty Esc arms double-Esc, second within 500ms opens rewind picker.
    assert_eq!(state.handle_esc(t0), crate::EscAction::ArmedDoubleEsc);
    assert_eq!(
        state.handle_esc(t0 + Duration::from_millis(300)),
        crate::EscAction::OpenRewindPicker
    );
    assert!(!state.should_quit);

    // 5. Beyond 500ms window resets and re-arms instead of opening rewind.
    assert_eq!(state.handle_esc(t0), crate::EscAction::ArmedDoubleEsc);
    assert_eq!(
        state.handle_esc(t0 + Duration::from_millis(650)),
        crate::EscAction::ArmedDoubleEsc
    );
}

#[test]
fn esc_closes_rewind_picker_diff_modal_and_reject_reason_before_cancel() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-esc2");
    let now = std::time::Instant::now();

    state.rewind_picker = Some(crate::RewindPickerState::new(Vec::new()));
    assert_eq!(state.handle_esc(now), crate::EscAction::ClosedOverlay);
    assert!(state.rewind_picker.is_none());

    state.approval_focus.diff_modal_open = true;
    assert_eq!(state.handle_esc(now), crate::EscAction::ClosedOverlay);
    assert!(!state.approval_focus.diff_modal_open);

    state.approval_focus.reject_reason_for = Some("appr-1".to_string());
    state.composer.set_text("bad change");
    assert_eq!(state.handle_esc(now), crate::EscAction::ClosedOverlay);
    assert!(state.approval_focus.reject_reason_for.is_none());
    assert!(state.composer.is_empty());
}

#[test]
fn ctrl_c_state_machine_cancels_clears_and_double_press_quits() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-c");
    let t0 = std::time::Instant::now();

    state.is_turn_running = true;
    assert_eq!(state.handle_ctrl_c(t0), crate::CtrlCAction::CancelTurn);
    assert!(!state.should_quit);
    state.is_turn_running = false;

    state.composer.set_text("draft");
    assert_eq!(state.handle_ctrl_c(t0), crate::CtrlCAction::ClearedInput);
    assert!(state.composer.is_empty());
    assert!(!state.should_quit);

    assert_eq!(state.handle_ctrl_c(t0), crate::CtrlCAction::ArmedQuit);
    assert!(!state.should_quit);
    assert_eq!(
        state.handle_ctrl_c(t0 + Duration::from_millis(500)),
        crate::CtrlCAction::Quit
    );
    assert!(state.should_quit);
}

#[test]
fn fuzzy_score_ranks_prefix_and_boundary_matches_and_tracks_indices() {
    assert!(crate::fuzzy_score("xyz", "src/app.rs").is_none());
    let (empty_score, empty_idx) = crate::fuzzy_score("", "doctor").expect("empty matches");
    assert_eq!(empty_score, 0);
    assert!(empty_idx.is_empty());

    let (prefix_score, prefix_idx) = crate::fuzzy_score("doc", "doctor").expect("prefix match");
    let (sub_score, sub_idx) = crate::fuzzy_score("doc", "read_ok_cmd").expect("sub match");
    assert!(prefix_score > sub_score);
    assert_eq!(prefix_idx, vec![0, 1, 2]);
    assert_eq!(sub_idx.len(), 3);

    let (file_score, _) = crate::fuzzy_score("ui", "apps/soma-tui/src/ui.rs").expect("file");
    let (dir_score, _) = crate::fuzzy_score("ui", "u_internal/alpha/beta.rs").expect("dir");
    assert!(file_score > dir_score);
}

#[test]
fn palette_matches_builtin_and_custom_slash_commands() {
    let custom = vec![soma_core::CustomCommandEntry {
        name: "ship".to_string(),
        description: "Run release checklist".to_string(),
        scope: "workspace".to_string(),
        template: "Check release notes for $ARGUMENTS".to_string(),
        source_path: std::path::PathBuf::from(".soma/commands/ship.md"),
    }];
    let pal = crate::compute_palette("/sh", 3, &custom, None).expect("slash palette");
    assert_eq!(pal.mode, crate::PaletteMode::SlashCommand);
    let ship = pal
        .items
        .iter()
        .find(|i| i.label == "/ship")
        .expect("custom command included");
    assert!(ship.needs_arg);
    assert_eq!(ship.badge, "custom·workspace");
    assert_eq!(pal.accept_text(true), Some(("/ship ".to_string(), false)));

    let doc = crate::compute_palette("/doc", 4, &custom, None).expect("doctor palette");
    assert_eq!(doc.items[0].label, "/doctor");
    assert_eq!(doc.accept_text(true), Some(("/doctor".to_string(), true)));
    assert_eq!(doc.accept_text(false), Some(("/doctor".to_string(), false)));
}

#[test]
fn palette_at_file_preserves_line_range_suffix() {
    let files = vec![
        "apps/soma-tui/src/app.rs".to_string(),
        "apps/soma-tui/src/ui.rs".to_string(),
        "README.md".to_string(),
    ];
    let text = "inspect @tui/ui#L10-L30";
    let pal = crate::compute_palette(text, text.len(), &[], Some(&files)).expect("@file palette");
    assert_eq!(pal.mode, crate::PaletteMode::AtFile);
    assert_eq!(pal.preserved_suffix, "#L10-L30");
    assert_eq!(pal.items[0].label, "apps/soma-tui/src/ui.rs");
    assert_eq!(
        pal.accept_text(true),
        Some(("@apps/soma-tui/src/ui.rs#L10-L30".to_string(), false))
    );
}

#[test]
fn palette_dismissal_sticks_until_query_changes() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-pal");
    state.handle_input_char('/');
    assert!(state.palette.is_some());
    state.dismiss_palette();
    assert!(state.palette.is_none());
    state.refresh_palette();
    assert!(state.palette.is_none());
    state.handle_input_char('d');
    assert!(state.palette.is_some());
}

fn make_pending_approval(
    id: &str,
    tool: &str,
    diff: Option<&str>,
) -> soma_core::PendingToolApproval {
    soma_core::PendingToolApproval {
        approval_id: id.to_string(),
        session_id: "s1".to_string(),
        call: axon_protocol::ToolCallRequest {
            call_id: format!("call_{id}"),
            tool_name: tool.to_string(),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
            access_mode: axon_protocol::ToolAccessMode::Mutating,
            timeout_ms: Some(30_000),
        },
        reason: "mutation requires confirmation".to_string(),
        summary: format!("edit via {tool}"),
        unified_diff: diff.map(ToString::to_string),
        created_at_ms: 1000,
        origin_from_llm: true,
        wrapper_tool_name: None,
        persist_rule_blocked_reason: None,
        persist_rule_preview: None,
    }
}

#[test]
fn route_approval_key_handles_single_keys_and_respects_guards() {
    use crossterm::event::{KeyCode, KeyModifiers};
    let pending = vec![
        make_pending_approval("appr_1", "write_file", None),
        make_pending_approval("appr_2", "run_command", None),
    ];
    let mut focus = crate::ApprovalFocusState::default();

    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('y'),
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::ApproveOnce("appr_1".to_string()))
    );
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('s'),
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::ApproveSession(
            "appr_1".to_string()
        ))
    );
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('a'),
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::ApproveAlways(
            "appr_1".to_string()
        ))
    );
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('n'),
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::Reject("appr_1".to_string()))
    );
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('e'),
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::EnterRejectReason(
            "appr_1".to_string()
        ))
    );
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('v'),
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::ToggleDiffView)
    );
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Tab,
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::CycleNext)
    );

    focus.selected_idx = 1;
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('y'),
            KeyModifiers::NONE
        ),
        Some(crate::ApprovalKeyAction::ApproveOnce("appr_2".to_string()))
    );

    // Blocked when input non-empty, overlay open, or reject-reason mode active.
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            false,
            false,
            KeyCode::Char('y'),
            KeyModifiers::NONE
        ),
        None
    );
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            true,
            KeyCode::Char('y'),
            KeyModifiers::NONE
        ),
        None
    );
    focus.reject_reason_for = Some("appr_2".to_string());
    assert_eq!(
        crate::route_approval_key(
            &pending,
            &focus,
            true,
            false,
            KeyCode::Char('y'),
            KeyModifiers::NONE
        ),
        None
    );
}

#[test]
fn inline_approval_bar_and_diff_modal_render_at_wide_and_narrow() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-appr-ui");
    state.pending_approvals = vec![make_pending_approval(
        "appr_ui_1",
        "write_file",
        Some("--- a/demo.rs\n+++ b/demo.rs\n@@ -1,2 +1,2 @@\n-old();\n+new();\n"),
    )];

    let wide = sample_buffer_text(120, 36, &state);
    let wide_compact: String = wide.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(wide.contains("APPROVAL [1/1]"));
    assert!(wide_compact.contains("[y]一次"));
    assert!(wide_compact.contains("[s]本会话"));
    assert!(wide_compact.contains("[a]永久规则"));
    assert!(wide_compact.contains("[e]拒绝并反馈"));

    let narrow = sample_buffer_text(80, 24, &state);
    assert!(narrow.contains("APPROVAL [1/1]"));

    state.approval_focus.diff_modal_open = true;
    let modal_wide = sample_buffer_text(120, 36, &state);
    assert!(modal_wide.contains("Approval Diff"));
    assert!(modal_wide.contains("appr_ui_1"));
}

#[test]
fn tool_output_card_streams_folds_last_8_lines_and_toggles_with_ctrl_o() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-tool");
    state.apply_bridge_event(BridgeEvent::ToolCallProposed {
        session_id: "s1".to_string(),
        call_id: "c1".to_string(),
        tool_name: "run_command".to_string(),
        access_mode: axon_protocol::ToolAccessMode::Mutating,
        arguments_preview: "cargo test".to_string(),
    });
    for i in 1..=14 {
        state.apply_bridge_event(BridgeEvent::ToolOutputDelta {
            session_id: "s1".to_string(),
            call_id: "c1".to_string(),
            tool_name: "run_command".to_string(),
            stream: "stdout".to_string(),
            chunk: format!("out-line-{i}\n"),
        });
    }
    state.apply_bridge_event(BridgeEvent::ToolCallFinished {
        session_id: "s1".to_string(),
        call_id: "c1".to_string(),
        tool_name: "run_command".to_string(),
        ok: true,
        output_preview: "done".to_string(),
        offloaded_handle: None,
        unified_diff: None,
        sandbox_probe: Some(soma_core::SandboxProbeReport {
            requested: soma_core::SandboxProfile::WorkspaceStrict,
            active: soma_core::SandboxProfile::WorkspaceStrict,
            backend: "appcontainer".to_string(),
            degraded_reason: None,
        }),
    });

    let card = state
        .feed
        .iter()
        .find_map(|e| e.tool_card.as_ref())
        .expect("tool card exists");
    assert_eq!(card.status, crate::ToolCardStatus::Success);
    assert!(card.collapsed);
    assert!(card.elapsed_ms.is_some());
    let (hidden, visible) = card.visible_output_lines();
    assert_eq!(hidden, 6);
    assert_eq!(visible.len(), 8);
    assert_eq!(visible.first().copied(), Some("out-line-7"));
    assert_eq!(visible.last().copied(), Some("out-line-14"));

    let collapsed_ui = sample_buffer_text(120, 36, &state);
    assert!(collapsed_ui.contains("✓ OK"));
    assert!(collapsed_ui.contains("6 earlier lines hidden"));
    assert!(collapsed_ui.contains("Ctrl+O"));

    assert!(state.toggle_latest_tool_card_fold());
    let card_expanded = state
        .feed
        .iter()
        .find_map(|e| e.tool_card.as_ref())
        .expect("tool card exists");
    assert!(!card_expanded.collapsed);
    assert_eq!(card_expanded.visible_output_lines().0, 0);
}

#[test]
fn tool_output_card_truncates_stream_buffer_on_utf8_boundary() {
    let mut card = crate::ToolCardMeta {
        call_id: "c-utf8".to_string(),
        tool_name: "run_command".to_string(),
        access_mode: None,
        arguments_preview: String::new(),
        status: crate::ToolCardStatus::Running,
        started_at: None,
        elapsed_ms: None,
        sandbox_badge: None,
        stream_output: String::new(),
        collapsed: true,
    };
    let chunk = "中".repeat(25_000); // 75_000 bytes > 64 KiB cap
    card.append_chunk(&chunk);
    assert!(card.stream_output.len() <= crate::MAX_TOOL_STREAM_BYTES);
    assert!(std::str::from_utf8(card.stream_output.as_bytes()).is_ok());
}

#[test]
fn startup_session_mode_and_most_recent_selection() {
    assert_eq!(
        crate::resolve_startup_mode("main", false, None),
        crate::StartupSessionMode::Named("main".to_string())
    );
    assert_eq!(
        crate::resolve_startup_mode("main", true, None),
        crate::StartupSessionMode::ContinueMostRecent
    );
    assert_eq!(
        crate::resolve_startup_mode("main", false, Some("")),
        crate::StartupSessionMode::InteractivePicker
    );
    assert_eq!(
        crate::resolve_startup_mode("main", false, Some("  s-42  ")),
        crate::StartupSessionMode::ResumeExact("s-42".to_string())
    );

    let entries = vec![
        crate::SessionPickerEntry {
            session_id: "old".to_string(),
            turn_count: 2,
            model_id: "m1".to_string(),
            provider_id: "p".to_string(),
            permission_mode: soma_core::PermissionMode::SafeAuto,
            last_seq: 4,
            last_activity_ms: 1000,
            last_activity_summary: "hello".to_string(),
        },
        crate::SessionPickerEntry {
            session_id: "newest".to_string(),
            turn_count: 5,
            model_id: "deepseek-chat".to_string(),
            provider_id: "deepseek".to_string(),
            permission_mode: soma_core::PermissionMode::AutoEdit,
            last_seq: 12,
            last_activity_ms: 9000,
            last_activity_summary: "fix tests".to_string(),
        },
    ];
    let best = crate::select_most_recent_session(&entries).expect("best session");
    assert_eq!(best.session_id, "newest");

    let mut state = AppState::new("http://127.0.0.1:4780", "tui-picker");
    state.session_picker = Some(crate::SessionPickerState::new(entries));
    let rendered = sample_buffer_text(120, 36, &state);
    assert!(rendered.contains("Resume Session"));
    assert!(rendered.contains("newest"));
    assert!(rendered.contains("deepseek-chat"));
    assert!(rendered.contains("auto_edit"));
    assert!(rendered.contains("fix tests"));
}

#[test]
fn summarize_rollout_records_json_extracts_latest_message_and_ts() {
    let records = vec![
        (
            1000,
            serde_json::json!({
                "type": "session_started",
                "model_id": "deepseek-chat"
            }),
        ),
        (
            2500,
            serde_json::json!({
                "type": "turn_appended",
                "turn_index": 1,
                "segments": [
                    { "kind": "user_message", "content": "Refactor   the\ncomposer module" },
                    { "kind": "assistant_message", "content": "Done! All unit tests pass." }
                ]
            }),
        ),
    ];
    let (ts, summary) = crate::summarize_rollout_records_json(&records);
    assert_eq!(ts, 2500);
    assert_eq!(summary, "Done! All unit tests pass.");

    let tool_only = vec![(
        3000,
        serde_json::json!({
            "type": "tool_call_recorded",
            "request": { "tool_name": "read_file" }
        }),
    )];
    let (t2, s2) = crate::summarize_rollout_records_json(&tool_only);
    assert_eq!(t2, 3000);
    assert_eq!(s2, "tool: read_file");
}

#[test]
fn palette_overlay_renders_cleanly_above_composer() {
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-pal-ui");
    state.handle_input_char('/');
    state.handle_input_char('d');
    let rendered = sample_buffer_text(120, 36, &state);
    assert!(rendered.contains("Commands (/d)"));
    assert!(rendered.contains("/doctor"));
    assert!(rendered.contains("/diff"));
}

#[test]
fn parses_reflect_tier_and_plan_review_slash_commands() {
    assert_eq!(SlashCommand::parse("/reflect"), Some(SlashCommand::Reflect));
    assert_eq!(
        SlashCommand::parse("/reflect promote cand_1"),
        Some(SlashCommand::ReflectPromote("cand_1".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/reflect rollback cand_2"),
        Some(SlashCommand::ReflectRollback("cand_2".to_string()))
    );
    assert_eq!(
        SlashCommand::parse("/reflect bogus"),
        Some(SlashCommand::Help)
    );

    assert_eq!(
        SlashCommand::parse("/tier"),
        Some(SlashCommand::ModelTier(None))
    );
    assert_eq!(
        SlashCommand::parse("/tier planner"),
        Some(SlashCommand::ModelTier(Some(ModelTier::Planner)))
    );
    assert_eq!(
        SlashCommand::parse("/tier executor"),
        Some(SlashCommand::ModelTier(Some(ModelTier::Executor)))
    );
    assert_eq!(
        SlashCommand::parse("/tier fast"),
        Some(SlashCommand::ModelTier(Some(ModelTier::Fast)))
    );
    assert_eq!(
        SlashCommand::parse("/tier fallback"),
        Some(SlashCommand::ModelTier(Some(ModelTier::Fallback)))
    );
    assert_eq!(
        SlashCommand::parse("/tier invalid"),
        Some(SlashCommand::Help)
    );

    assert_eq!(
        SlashCommand::parse("/plan-approve"),
        Some(SlashCommand::PlanApprove)
    );
    assert_eq!(
        SlashCommand::parse("/plan-reject"),
        Some(SlashCommand::PlanReject(None))
    );
    assert_eq!(
        SlashCommand::parse("/plan-reject split step 2"),
        Some(SlashCommand::PlanReject(Some("split step 2".to_string())))
    );
}

#[test]
fn plan_review_sse_key_routing_and_banner_render() {
    use crossterm::event::{KeyCode, KeyModifiers};
    let mut state = AppState::new("http://127.0.0.1:4780", "tui-plan");
    let plan = PlanReviewItem {
        plan_id: "plan_1".to_string(),
        session_id: "s1".to_string(),
        title: "Refactor router".to_string(),
        summary: "Extract helper and add tests.".to_string(),
        steps: vec!["Step 1".to_string(), "Step 2".to_string()],
        status: PlanReviewStatus::Pending,
        created_at_ms: 100,
        feedback: None,
    };

    state.apply_bridge_event(BridgeEvent::PlanReviewProposed {
        session_id: "s1".to_string(),
        plan,
    });
    assert_eq!(
        state.pending_plan_review.as_ref().map(|p| p.status),
        Some(PlanReviewStatus::Pending)
    );

    let rendered = sample_buffer_text(120, 36, &state);
    let rendered_compact: String = rendered.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(rendered.contains("PLAN REVIEW"));
    assert!(rendered.contains("Refactor router (2 steps)"));
    assert!(rendered_compact.contains("[p]批准执行"));
    assert!(rendered_compact.contains("[r]驳回计划"));

    assert_eq!(
        crate::route_plan_review_key(
            state.pending_plan_review.as_ref(),
            true,
            true,
            false,
            KeyCode::Char('p'),
            KeyModifiers::NONE
        ),
        Some(crate::PlanReviewKeyAction::Approve("plan_1".to_string()))
    );
    assert_eq!(
        crate::route_plan_review_key(
            state.pending_plan_review.as_ref(),
            true,
            true,
            false,
            KeyCode::Char('r'),
            KeyModifiers::NONE
        ),
        Some(crate::PlanReviewKeyAction::Reject("plan_1".to_string()))
    );
    // Blocked when approvals pending or composer non-empty or overlay open.
    assert_eq!(
        crate::route_plan_review_key(
            state.pending_plan_review.as_ref(),
            false,
            true,
            false,
            KeyCode::Char('p'),
            KeyModifiers::NONE
        ),
        None
    );

    state.apply_bridge_event(BridgeEvent::PlanReviewResolved {
        session_id: "s1".to_string(),
        plan_id: "plan_1".to_string(),
        approved: true,
        permission_mode: soma_core::PermissionMode::AutoEdit,
        feedback: Some("looks good".to_string()),
    });
    assert_eq!(
        state.pending_plan_review.as_ref().map(|p| p.status),
        Some(PlanReviewStatus::Approved)
    );
    assert_eq!(
        crate::route_plan_review_key(
            state.pending_plan_review.as_ref(),
            true,
            true,
            false,
            KeyCode::Char('p'),
            KeyModifiers::NONE
        ),
        None
    );
    let after = sample_buffer_text(120, 36, &state);
    let after_compact: String = after.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(!after.contains("PLAN REVIEW · plan_1"));
    assert!(!after_compact.contains("p:批准执行"));
}

#[test]
fn doctor_autonomy_lines_and_new_bridge_events() {
    let mut report = String::from("Bridge:   OK");
    let lsp = soma_core::LspStatusOverview {
        workspace_root: ".".to_string(),
        detected_languages: vec!["rust".to_string()],
        servers: Vec::new(),
        total_errors: 2,
        total_warnings: 5,
        diagnostics: Vec::new(),
    };
    let tier = soma_core::ModelTierView {
        session_id: "s1".to_string(),
        tier: ModelTier::Planner,
        effective_model: "claude-opus".to_string(),
        configured_tiers: std::collections::BTreeMap::new(),
    };
    crate::append_autonomy_doctor_lines(&mut report, Ok(&lsp), Ok(&tier), Ok(&[]));
    assert!(report.contains("LSP:      none (errors=2, warnings=5)"));
    assert!(report.contains("Tier:     planner (claude-opus)"));
    assert!(report.contains("Evolve:   0 candidate(s) (run /reflect to review/promote)"));

    let mut state = AppState::new("http://127.0.0.1:4780", "tui-ev");
    state.apply_bridge_event(BridgeEvent::ModelTierSwitched {
        session_id: "s1".to_string(),
        tier: ModelTier::Fast,
        model_id: "fast-model".to_string(),
    });
    state.apply_bridge_event(BridgeEvent::ReflectionCompleted {
        session_id: "s1".to_string(),
        candidate_count: 3,
        new_candidates: 1,
    });
    state.apply_bridge_event(BridgeEvent::MemoryCandidateUpdated {
        session_id: "s1".to_string(),
        candidate_id: "c1".to_string(),
        status: "promoted".to_string(),
    });
    state.apply_bridge_event(BridgeEvent::Notification {
        session_id: "s1".to_string(),
        kind: "info".to_string(),
        message: "autonomy ok".to_string(),
    });
    assert!(state.feed.iter().any(|e| e.body.contains("fast-model")));
    assert!(state.feed.iter().any(|e| e.body.contains("3 candidate(s)")));
    assert!(state.feed.iter().any(|e| e.body.contains("c1 -> promoted")));
    assert!(state.feed.iter().any(|e| e.body.contains("autonomy ok")));
}

#[test]
fn w4a_slots_and_race_commands_formatters_and_events() {
    assert_eq!(SlashCommand::parse("/slots"), Some(SlashCommand::Slots));
    assert_eq!(SlashCommand::parse("/race"), Some(SlashCommand::Race));

    let catalog = crate::builtin_slash_catalog();
    assert!(catalog.iter().any(|c| c.command == "/slots"));
    assert!(catalog.iter().any(|c| c.command == "/race"));

    // Standalone healthy-slots formatting
    let offline = soma_core::HealthySlotsResponse {
        online: false,
        standalone_mode: true,
        mode: "standalone_mode".to_string(),
        reason: Some("engine offline".to_string()),
        writer: None,
        readonly: None,
        selected: None,
        local_coprocessor: None,
        local_coprocessor_enabled: false,
        captured_at_ms: 100,
    };
    let offline_txt = crate::format_healthy_slots_report(&offline);
    assert!(offline_txt.contains("standalone_mode"));
    assert!(offline_txt.contains("engine offline"));

    // Online healthy-slots formatting with exclusions + LAN coprocessor
    let online = soma_core::HealthySlotsResponse {
        online: true,
        standalone_mode: false,
        mode: "pool_connected".to_string(),
        reason: None,
        writer: Some(soma_core::SlotHealthRoutingDecision {
            role: "writer".to_string(),
            task_profile: None,
            healthy_slots: vec![soma_core::ScoredSlotCandidate {
                slot_id: "w-good".to_string(),
                role_tier: "free_writer".to_string(),
                score: 92.5,
                degraded: false,
                circuit_state: None,
                profile: None,
                reason: "healthy".to_string(),
            }],
            exclude_slots: vec!["w-bad".to_string()],
            exclusions: vec![soma_core::ExcludedSlotRecommendation {
                slot_id: "w-bad".to_string(),
                reason: "circuit state Open".to_string(),
            }],
            all_degraded_fallback: false,
            fallback_slots: Vec::new(),
            diagnostic: "selected 1 healthy writer slot(s)".to_string(),
        }),
        readonly: None,
        selected: None,
        local_coprocessor: Some(soma_core::LocalCoprocessorSelection {
            slot_id: "lan-qwen35-9b".to_string(),
            is_lan_or_local: true,
            p95_ms: Some(140),
            success_rate: Some(0.98),
            reason: "selected healthy LAN readonly coprocessor".to_string(),
        }),
        local_coprocessor_enabled: true,
        captured_at_ms: 200,
    };
    let online_txt = crate::format_healthy_slots_report(&online);
    assert!(online_txt.contains("w-good"));
    assert!(online_txt.contains("w-bad"));
    assert!(online_txt.contains("circuit state Open"));
    assert!(online_txt.contains("lan-qwen35-9b"));
    assert!(online_txt.contains("LAN/local"));

    // Empty race report formatting
    let empty_race = crate::format_best_of_n_race_report(None);
    assert!(empty_race.contains("no Best-of-N race"));

    // Populated Best-of-N race formatting + SSE event handling
    let winner = soma_core::WorktreeCandidateEvaluation {
        candidate_id: "cand-min".to_string(),
        worktree_path: "/tmp/wt-min".to_string(),
        branch: Some("cand/min".to_string()),
        slot_id: Some("slot-a".to_string()),
        model_id: Some("model-a".to_string()),
        boundary_clean: true,
        owned_files_violations: Vec::new(),
        verify_ran: true,
        verify_ok: true,
        timed_out: false,
        exit_code: Some(0),
        added_lines: 1,
        removed_lines: 1,
        total_changed_lines: 2,
        changed_files: vec!["src/lib.rs".to_string()],
        untracked_files: Vec::new(),
        verify_duration_ms: 120,
        total_duration_ms: 220,
        verify_output_preview: "ok".to_string(),
        elimination_reason: None,
        diff_preview: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-1\n+42\n".to_string(),
        diff_truncated: false,
    };
    let loser = soma_core::WorktreeCandidateEvaluation {
        candidate_id: "cand-fail".to_string(),
        worktree_path: "/tmp/wt-fail".to_string(),
        branch: Some("cand/fail".to_string()),
        slot_id: Some("slot-b".to_string()),
        model_id: Some("model-b".to_string()),
        boundary_clean: true,
        owned_files_violations: Vec::new(),
        verify_ran: true,
        verify_ok: false,
        timed_out: false,
        exit_code: Some(1),
        added_lines: 5,
        removed_lines: 2,
        total_changed_lines: 7,
        changed_files: vec!["src/lib.rs".to_string()],
        untracked_files: Vec::new(),
        verify_duration_ms: 80,
        total_duration_ms: 180,
        verify_output_preview: "failed".to_string(),
        elimination_reason: Some("verify command failed (exit_code=1)".to_string()),
        diff_preview: String::new(),
        diff_truncated: false,
    };
    let report = soma_core::BestOfNSelectionReport {
        verify_command: "cargo test".to_string(),
        timeout_ms: 10_000,
        evaluated_count: 2,
        auto_merged: false,
        winner: Some(winner.clone()),
        winner_unified_diff: Some(winner.diff_preview.clone()),
        eliminated: vec![loser.clone()],
        all_candidates: vec![winner, loser],
    };
    let race_txt = crate::format_best_of_n_race_report(Some(&report));
    assert!(race_txt.contains("cand-min"));
    assert!(race_txt.contains("2 lines"));
    assert!(race_txt.contains("exit_code=0"));
    assert!(race_txt.contains("cand-fail"));
    assert!(race_txt.contains("verify command failed (exit_code=1)"));
    assert!(race_txt.contains("/apply /tmp/wt-min src/lib.rs --confirm"));

    let mut state = AppState::new("http://127.0.0.1:4780", "tui-w4a");
    state.apply_bridge_event(BridgeEvent::BestOfNRaceCompleted {
        session_id: "s1".to_string(),
        report: report.clone(),
    });
    assert_eq!(state.last_race_report, Some(report));
    assert!(state.feed.iter().any(|e| {
        e.title == "BEST-OF-N RACE COMPLETED"
            && e.body.contains("cand-min")
            && e.diff.as_deref().is_some_and(|d| d.contains("+42"))
    }));

    state.apply_bridge_event(BridgeEvent::CoprocessorSummaryReady {
        session_id: "s1".to_string(),
        call_id: "call_1".to_string(),
        tool_name: "run_command".to_string(),
        archive_ref: "ingress:call_1".to_string(),
        slot_id: "lan-gemma4-e4b".to_string(),
        summary: "3 warnings, 0 errors".to_string(),
    });
    assert!(state.feed.iter().any(|e| {
        e.title.contains("lan-gemma4-e4b") && e.body.contains("3 warnings, 0 errors")
    }));
}

#[tokio::test]
async fn w4a_tui_http_client_healthy_slots_and_race_roundtrip() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge")
    .into_shared();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "tui-w4a".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .expect("create session");
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");

    let client = BridgeHttpClient::new(&handle.base_url()).expect("client");
    let slots = client.healthy_slots().await.expect("healthy_slots");
    assert!(slots.standalone_mode);
    assert!(!slots.online);

    let latest = client
        .latest_race_report("tui-w4a")
        .await
        .expect("latest_race");
    assert!(latest.is_none());

    let dag_res = client
        .validate_plan_dag(
            "tui-w4a",
            &soma_core::ValidatePlanDagRequest {
                slices: vec![soma_core::PlanParallelSlice {
                    slice_id: "s1".to_string(),
                    title: "Edit lib".to_string(),
                    owned_files: vec!["src/lib.rs".to_string()],
                    depends_on: Vec::new(),
                }],
            },
        )
        .await
        .expect("validate dag");
    assert!(dag_res.valid);

    handle.shutdown();
}
