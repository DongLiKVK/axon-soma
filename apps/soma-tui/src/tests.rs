use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_memory::{MemoryQuery, MemoryScope};
use axon_protocol::{ConfirmedWatermark, SessionMode, TrustTier};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use soma_core::{
    AttachClientRequest, AxonEngineStatus, BridgeConfig, BridgeEvent, BridgeServerConfig,
    CreateSessionRequest, SessionBridge, SessionSummary, SubmitTurnRequest, ViewMode,
    WriteMemoryRequest, start_bridge_server,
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
        last_seq: 1,
        turn_count: 0,
        confirmed_watermark: None,
        attached_clients: Vec::new(),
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
    assert_eq!(state.next_view_mode(), ViewMode::GeekTui);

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
        last_seq: 4,
        turn_count: 2,
        confirmed_watermark: Some(ConfirmedWatermark {
            turn_index: 2,
            prefix_sha256: "deadbeefcafebabe".to_string(),
            confirmed_segment_count: 2,
        }),
        attached_clients: Vec::new(),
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
    assert!(text.contains("AXON SOMA"));
    assert!(text.contains("demo-1"));
    assert!(text.contains("4771 ONLINE"));
    assert!(text.contains("deadbeef"));
    assert!(text.contains("Sessions"));
    assert!(text.contains("Ready for dual-mode handoff"));

    state.show_sidebar = false;
    let compact = sample_buffer_text(80, 24, &state);
    assert!(compact.contains("AXON SOMA"));
}

#[test]
fn non_loopback_bridge_url_rejected() {
    let err = BridgeHttpClient::new("http://192.168.1.9:4780").unwrap_err();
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
