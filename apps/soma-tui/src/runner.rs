use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use soma_core::{
    AttachClientRequest, AxonEngineConfig, BridgeConfig, BridgeServerConfig, BridgeServerHandle,
    CreateSessionRequest, DEFAULT_BRIDGE_HOST, SessionBridge, ViewMode, start_bridge_server,
};

use crate::{
    AppState, BridgeHttpClient, FeedKind, SessionPickerEntry, SessionPickerState,
    StartupSessionMode, event_loop, format_setup_guide, parse_engine_jobs, render,
    resolve_startup_mode, select_most_recent_session, sort_sessions_most_recent,
    summarize_rollout_records_json,
};

/// Options passed to [`run_tui`] from `soma-tui` or the unified `soma` binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiLaunchOptions {
    pub bridge_url: String,
    pub engine_url: String,
    pub no_engine: bool,
    pub data_dir: PathBuf,
    pub workspace: Option<PathBuf>,
    pub session: String,
    pub continue_last: bool,
    pub resume: Option<String>,
    pub embedded: bool,
    pub check: bool,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Launches the native `ratatui` TUI (or runs `--check` headless frame verification).
pub async fn run_tui(opts: TuiLaunchOptions) -> Result<(), Box<dyn std::error::Error>> {
    let (client, _embedded_guard) = init_bridge(&opts).await?;
    let mut state = AppState::new(client.base_url(), "soma-tui-local");
    if !opts.check {
        state.init_history(&opts.data_dir);
    }

    let startup_mode =
        resolve_startup_mode(&opts.session, opts.continue_last, opts.resume.as_deref());
    let resolved_session = match startup_mode {
        StartupSessionMode::Named(id) => {
            bootstrap_session(&client, &mut state, &id).await?;
            id
        }
        StartupSessionMode::ContinueMostRecent => {
            let entries = load_session_picker_entries(&client).await;
            if let Some(best) = select_most_recent_session(&entries) {
                let id = best.session_id.clone();
                attach_existing_session(&client, &mut state, &id, true).await?;
                state.push_feed(
                    FeedKind::System,
                    "CONTINUED SESSION",
                    format!("Attached to most recent session: {id}"),
                );
                id
            } else {
                bootstrap_session(&client, &mut state, &opts.session).await?;
                state.push_feed(
                    FeedKind::System,
                    "CONTINUE FALLBACK",
                    format!("No persisted sessions found; started '{}'.", opts.session),
                );
                opts.session.clone()
            }
        }
        StartupSessionMode::ResumeExact(id) => {
            let sessions = client.list_sessions().await.unwrap_or_default();
            if !sessions.iter().any(|s| s.session_id == id) {
                let available = if sessions.is_empty() {
                    "(none)".to_string()
                } else {
                    sessions
                        .iter()
                        .map(|s| s.session_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return Err(
                    format!("session '{id}' not found. Available sessions: {available}").into(),
                );
            }
            attach_existing_session(&client, &mut state, &id, true).await?;
            state.push_feed(
                FeedKind::System,
                "RESUMED SESSION",
                format!("Attached to session: {id}"),
            );
            id
        }
        StartupSessionMode::InteractivePicker => {
            let entries = load_session_picker_entries(&client).await;
            if opts.check || entries.is_empty() {
                let fallback = select_most_recent_session(&entries)
                    .map(|e| e.session_id.clone())
                    .unwrap_or_else(|| opts.session.clone());
                bootstrap_session(&client, &mut state, &fallback).await?;
                fallback
            } else {
                hydrate_shared_state(&client, &mut state, None).await;
                state.session_picker = Some(SessionPickerState::new(entries));
                state.status_line = "Select a session to resume".to_string();
                opts.session.clone()
            }
        }
    };

    if opts.check {
        let report = run_headless_check(&client, &mut state, &resolved_session).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    event_loop::run_interactive_loop(&client, &mut state).await?;
    Ok(())
}

async fn init_bridge(
    opts: &TuiLaunchOptions,
) -> Result<(BridgeHttpClient, Option<BridgeServerHandle>), Box<dyn std::error::Error>> {
    if opts.embedded {
        let data_dir = if opts.check {
            std::env::temp_dir().join(format!("axon-soma-tui-check-{}", now_ms()))
        } else {
            opts.data_dir.clone()
        };
        let engine = if opts.no_engine {
            None
        } else {
            Some(AxonEngineConfig {
                base_url: opts.engine_url.clone(),
                mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
                ..AxonEngineConfig::default()
            })
        };
        let bridge = SessionBridge::open(BridgeConfig {
            data_dir,
            workspace_root: opts.workspace.clone(),
            gateway: None,
            engine,
            budget_limits: BudgetLimits::default(),
        })?
        .into_shared();
        let handle = start_bridge_server(
            bridge,
            BridgeServerConfig {
                host: DEFAULT_BRIDGE_HOST.to_string(),
                port: 0,
            },
        )
        .await?;
        let client = BridgeHttpClient::new(&handle.base_url())?;
        return Ok((client, Some(handle)));
    }
    let client = BridgeHttpClient::new(&opts.bridge_url)?;
    Ok((client, None))
}

async fn bootstrap_session(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let sessions = client.list_sessions().await.unwrap_or_default();
    if !sessions.iter().any(|s| s.session_id == session_id) {
        let _ = client
            .create_session(&CreateSessionRequest {
                session_id: session_id.to_string(),
                model_id: "unconfigured".to_string(),
                provider_id: "axon-rs".to_string(),
                timestamp_ms: now_ms(),
            })
            .await?;
    }
    attach_existing_session(client, state, session_id, false).await
}

pub(crate) async fn attach_existing_session(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    replay_history: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let detail = client
        .attach_client(
            session_id,
            &AttachClientRequest {
                client_id: state.client_id.clone(),
                surface: ViewMode::NativeTui,
                attached_at_ms: now_ms(),
                switch_view_mode: true,
            },
        )
        .await?;
    if replay_history {
        state.replay_session_records(&detail);
    }
    state.apply_session_detail(detail);
    hydrate_shared_state(client, state, Some(session_id)).await;
    Ok(())
}

async fn hydrate_shared_state(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: Option<&str>,
) {
    state.sessions = client.list_sessions().await.unwrap_or_default();
    state.engine_status = client.engine_status().await.ok();
    state.engine_jobs = client
        .engine_jobs()
        .await
        .ok()
        .map(|v| parse_engine_jobs(&v))
        .unwrap_or_default();
    state.gateway_status = client.gateway_status().await.ok();
    if let Some(id) = session_id {
        state.pending_approvals = client.list_approvals(id).await.unwrap_or_default();
        state.clamp_approval_focus();
        if let Ok(usage) = client.usage_calls(id).await {
            state.apply_usage_calls(usage);
        }
    }
    if let Ok(ov) = client.list_extensions().await {
        state.apply_extensions_overview(ov);
    }
    if let Ok(cfg) = client.get_config().await {
        state.apply_config_view(&cfg);
    }
    state.custom_commands = client.list_commands().await.unwrap_or_default();
    if state.gateway_status.as_ref().is_none_or(|g| !g.configured) {
        let guide = format_setup_guide(state.gateway_status.as_ref(), state.engine_status.as_ref());
        state.push_feed(
            FeedKind::System,
            "FIRST-RUN SETUP · 首次使用引导 (/setup)",
            guide,
        );
    }
}

pub(crate) async fn load_session_picker_entries(
    client: &BridgeHttpClient,
) -> Vec<SessionPickerEntry> {
    let sessions = client.list_sessions().await.unwrap_or_default();
    let mut entries = Vec::with_capacity(sessions.len());
    for sum in sessions {
        let (last_activity_ms, last_activity_summary) =
            match client.list_records_page(&sum.session_id, 6).await {
                Ok(page) => {
                    let pairs: Vec<(u64, serde_json::Value)> = page
                        .records
                        .iter()
                        .filter_map(|rec| {
                            serde_json::to_value(&rec.event)
                                .ok()
                                .map(|val| (rec.timestamp_ms, val))
                        })
                        .collect();
                    summarize_rollout_records_json(&pairs)
                }
                Err(_) => (0, "idle".to_string()),
            };
        entries.push(SessionPickerEntry {
            session_id: sum.session_id,
            turn_count: sum.turn_count,
            model_id: sum.model_id,
            provider_id: sum.provider_id,
            permission_mode: sum.permission_mode,
            last_seq: sum.last_seq,
            last_activity_ms,
            last_activity_summary,
        });
    }
    sort_sessions_most_recent(&mut entries);
    entries
}

async fn run_headless_check(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let switched = client
        .switch_view_mode(session_id, ViewMode::Studio)
        .await?;
    assert_eq!(switched.view_mode, ViewMode::Studio);
    let back = client
        .switch_view_mode(session_id, ViewMode::NativeTui)
        .await?;
    assert_eq!(back.view_mode, ViewMode::NativeTui);
    state.active_session = Some(back);
    state.telemetry.prefix_bytes = 8192;
    state.push_feed_with_diff(
        FeedKind::Plan,
        "CHECK DIFF SAMPLE",
        "Rendering side-by-side & unified diff paths",
        Some(
            "--- a/demo.rs\n+++ b/demo.rs\n@@ -1,2 +1,2 @@\n-let x = 1;\n+let x = 2;\n".to_string(),
        ),
    );

    let mut term_wide = Terminal::new(TestBackend::new(120, 36))?;
    term_wide.draw(|f| render(f, state))?;

    let mut term_narrow = Terminal::new(TestBackend::new(80, 24))?;
    term_narrow.draw(|f| render(f, state))?;

    let engine_online = state.engine_status.as_ref().is_some_and(|e| e.ok);
    let sandbox_backend = state.sandbox_probe.as_ref().map(|s| s.backend.clone());
    let sandbox_degraded = state
        .sandbox_probe
        .as_ref()
        .is_some_and(|s| s.degraded_reason.is_some());

    Ok(serde_json::json!({
        "ok": true,
        "bridge_url": client.base_url(),
        "session_id": session_id,
        "view_mode_roundtrip": "native_tui -> studio -> native_tui",
        "rendered_frames": ["120x36", "80x24"],
        "engine_online": engine_online,
        "engine_pid": state.engine_status.as_ref().map(|e| e.pid),
        "free_writer_idle": state.engine_status.as_ref().map(|e| e.free_writer_idle),
        "sandbox_backend": sandbox_backend,
        "sandbox_degraded": sandbox_degraded,
    }))
}
