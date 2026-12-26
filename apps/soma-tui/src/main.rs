#![forbid(unsafe_code)]

mod commands;
mod event_loop;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use soma_core::{
    AttachClientRequest, AxonEngineConfig, BridgeConfig, BridgeServerConfig, BridgeServerHandle,
    CreateSessionRequest, DEFAULT_AXON_ENGINE_URL, DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT,
    SessionBridge, ViewMode, start_bridge_server,
};
use soma_tui::{
    AppState, BridgeHttpClient, FeedKind, format_setup_guide, parse_engine_jobs, render,
};

#[derive(Debug, Parser)]
#[command(name = "soma-tui", about = "Axon Soma native pure-Rust terminal UI")]
struct Cli {
    #[arg(long, default_value_t = format!("http://{DEFAULT_BRIDGE_HOST}:{DEFAULT_BRIDGE_PORT}"))]
    bridge_url: String,
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    engine_url: String,
    #[arg(long, default_value = ".soma")]
    data_dir: PathBuf,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long, default_value = "default")]
    session: String,
    #[arg(long)]
    embedded: bool,
    #[arg(long)]
    check: bool,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let (client, _embedded_guard) = init_bridge(&cli).await?;
    let mut state = AppState::new(client.base_url(), "soma-tui-local");

    bootstrap_session(&client, &mut state, &cli.session).await?;

    if cli.check {
        let report = run_headless_check(&client, &mut state, &cli.session).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    event_loop::run_interactive_loop(&client, &mut state).await?;
    Ok(())
}

async fn init_bridge(
    cli: &Cli,
) -> Result<(BridgeHttpClient, Option<BridgeServerHandle>), Box<dyn std::error::Error>> {
    if cli.embedded {
        let data_dir = if cli.check {
            std::env::temp_dir().join(format!("axon-soma-tui-check-{}", now_ms()))
        } else {
            cli.data_dir.clone()
        };
        let bridge = SessionBridge::open(BridgeConfig {
            data_dir,
            workspace_root: cli.workspace.clone(),
            gateway: None,
            engine: Some(AxonEngineConfig {
                base_url: cli.engine_url.clone(),
                mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
                ..AxonEngineConfig::default()
            }),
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
    let client = BridgeHttpClient::new(&cli.bridge_url)?;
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
    state.apply_session_detail(detail);
    state.sessions = client.list_sessions().await.unwrap_or_default();
    state.engine_status = client.engine_status().await.ok();
    state.engine_jobs = client
        .engine_jobs()
        .await
        .ok()
        .map(|v| parse_engine_jobs(&v))
        .unwrap_or_default();
    state.gateway_status = client.gateway_status().await.ok();
    state.pending_approvals = client.list_approvals(session_id).await.unwrap_or_default();
    if let Ok(ov) = client.list_extensions().await {
        state.apply_extensions_overview(ov);
    }
    if let Ok(cfg) = client.get_config().await {
        state.apply_config_view(&cfg);
    }
    state.custom_commands = client.list_commands().await.unwrap_or_default();
    if let Ok(usage) = client.usage_calls(session_id).await {
        state.apply_usage_calls(usage);
    }
    if state.gateway_status.as_ref().is_none_or(|g| !g.configured) {
        let guide = format_setup_guide(state.gateway_status.as_ref(), state.engine_status.as_ref());
        state.push_feed(
            FeedKind::System,
            "FIRST-RUN SETUP · 首次使用引导 (/setup)",
            guide,
        );
    }
    Ok(())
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
