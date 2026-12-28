#![forbid(unsafe_code)]

mod cli;

use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
#[cfg(feature = "embedded-bridge")]
use http::Method;
#[cfg(feature = "embedded-bridge")]
use soma_core::{
    AttachClientRequest, AxonEngineConfig, BridgeConfig, BridgeEvent, CreateSessionRequest,
    SessionBridge, ShutdownKind, SwitchViewModeRequest, ViewMode,
};
use soma_desktop::{
    AppWindowSpec, DesktopServerConfig, DesktopServerHandle, DesktopSupervisor, NativeTuiSpawner,
    TuiSpawner, launch_app_window_child, start_desktop_server,
};
#[cfg(feature = "embedded-bridge")]
use soma_desktop::{
    DesktopBackend, DesktopMeta, DryRunTuiSpawner, OpenTuiRequest, OpenTuiResponse,
};
#[cfg(feature = "embedded-bridge")]
use tokio::time::timeout;

use cli::{Cli, build_backend};
#[cfg(feature = "embedded-bridge")]
use cli::{http_call, now_ms};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if cli.check {
        let report = run_headless_check(&cli).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let supervisor = Arc::new(DesktopSupervisor::open(cli.data_dir.clone())?);
    if let Ok(report) = supervisor.inspect_reopen_state()
        && report.requires_confirmation
    {
        eprintln!(
            "[axon-soma-desktop] recovery confirmation required before resuming ({} pending finding(s), conflicts={})",
            report.findings.len(),
            report.has_conflicts
        );
    }

    let (backend, effective_port) = build_backend(&cli)?;
    let spawner: Arc<dyn TuiSpawner> = Arc::new(NativeTuiSpawner);
    let server_cfg = DesktopServerConfig {
        host: cli.host.clone(),
        port: effective_port,
        engine_url: if cli.no_engine {
            None
        } else {
            Some(cli.engine_url.clone())
        },
        data_dir: cli.data_dir.clone(),
    };
    #[cfg(feature = "embedded-bridge")]
    let embedded_bridge = match &backend {
        DesktopBackend::Embedded(bridge) => Some(Arc::clone(bridge)),
        DesktopBackend::Attached { .. } => None,
    };
    let handle = start_desktop_server(backend, spawner, server_cfg).await?;
    let base_url = handle.base_url();

    let (shell, _window_child) = if cli.no_launch {
        ("headless".to_string(), None)
    } else {
        let (kind, child) = launch_app_window_child(&AppWindowSpec {
            url: base_url.clone(),
            profile_dir: cli.data_dir.join("webview-profile"),
            width: 1440,
            height: 920,
        })?;
        (kind, Some(child))
    };

    println!(
        "{}",
        serde_json::json!({
            "ok": true,
            "name": "axon-soma-desktop",
            "listening": base_url,
            "session": cli.session,
            "shell": shell,
            "mode": if cli.bridge_url.is_some() { "attached" } else { "embedded" },
            "engine_configured": !cli.no_engine,
        })
    );

    if !cli.no_launch || cli.auto_exit {
        wait_for_desktop_exit(
            &handle,
            Duration::from_millis(1500),
            Duration::from_secs(120),
        )
        .await;
    } else {
        let mut buf = String::new();
        let _ = std::io::stdin().read_line(&mut buf);
    }
    let _ = supervisor.shutdown_and_reap("synoe desktop exit");
    #[cfg(feature = "embedded-bridge")]
    if let Some(bridge) = embedded_bridge {
        let _ = bridge
            .shutdown_runtime_and_drain(ShutdownKind::UserExit, Some("synoe desktop exit"))
            .await;
    }
    handle.shutdown();
    Ok(())
}

/// Waits for either all desktop windows to close (or go stale) OR a non-empty stdin line.
/// Uses a detached OS thread instead of `tokio::task::spawn_blocking` so Tokio runtime drop
/// never hangs waiting on a blocked `stdin().read_line()` kernel call.
pub(crate) async fn wait_for_desktop_exit(
    handle: &DesktopServerHandle,
    grace_period: Duration,
    stale_after: Duration,
) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let mut buf = String::new();
        if matches!(std::io::stdin().read_line(&mut buf), Ok(n) if n > 0) {
            let _ = tx.send(());
        }
    });
    tokio::select! {
        _ = handle.wait_for_all_windows_closed(grace_period, stale_after) => {}
        Ok(()) = rx => {}
    }
}

#[cfg(not(feature = "embedded-bridge"))]
async fn run_headless_check(_cli: &Cli) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    Err("headless --check requires the 'embedded-bridge' feature".into())
}

#[cfg(feature = "embedded-bridge")]
async fn run_headless_check(cli: &Cli) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let temp_dir = std::env::temp_dir().join(format!("axon-soma-desktop-check-{}", now_ms()));
    let engine = if cli.no_engine {
        None
    } else {
        Some(AxonEngineConfig {
            base_url: cli.engine_url.clone(),
            mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
            ..AxonEngineConfig::default()
        })
    };
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: temp_dir.clone(),
        workspace_root: cli.workspace.clone(),
        gateway: None,
        engine,
        budget_limits: axon_budget::BudgetLimits::default(),
    })?;
    bridge.set_require_axon_engine_for_subagents(true);
    let bridge = bridge.into_shared();
    let mut rx = bridge.subscribe();

    let spawner: Arc<dyn TuiSpawner> = Arc::new(DryRunTuiSpawner);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        spawner,
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: if cli.no_engine {
                None
            } else {
                Some(cli.engine_url.clone())
            },
            data_dir: temp_dir.clone(),
        },
    )
    .await?;
    let addr = handle.addr();
    let token = handle.auth_token().to_string();

    let ui_html = http_call(addr, Method::GET, "/", None, None).await?;
    let ui_css = http_call(addr, Method::GET, "/styles.css", None, None).await?;
    let ui_js = http_call(addr, Method::GET, "/app.js", None, None).await?;
    let ui_assets_ok = ui_html.0 == 200
        && String::from_utf8_lossy(&ui_html.1).contains("Axon Soma")
        && ui_css.0 == 200
        && ui_js.0 == 200;

    let meta_bytes = http_call(addr, Method::GET, "/desktop/meta", None, Some(&token)).await?;
    let meta: DesktopMeta = serde_json::from_slice(&meta_bytes.1)?;
    let health_bytes = http_call(addr, Method::GET, "/health", None, None).await?;
    let health: serde_json::Value = serde_json::from_slice(&health_bytes.1)?;

    let (engine_online, engine_pid) = if cli.no_engine {
        (false, None)
    } else {
        match http_call(addr, Method::GET, "/v1/engine/status", None, Some(&token)).await {
            Ok((200, bytes)) => {
                let status: serde_json::Value = serde_json::from_slice(&bytes)?;
                (
                    status["ok"].as_bool().unwrap_or(false),
                    status["pid"].as_u64(),
                )
            }
            _ => (false, None),
        }
    };

    let sid = cli.session.as_str();
    let create_req = serde_json::to_vec(&CreateSessionRequest {
        session_id: sid.to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: now_ms(),
    })?;
    let _ = http_call(
        addr,
        Method::POST,
        "/v1/sessions",
        Some(create_req),
        Some(&token),
    )
    .await?;

    let attach_req = serde_json::to_vec(&AttachClientRequest {
        client_id: "soma-desktop-check".to_string(),
        surface: ViewMode::Studio,
        attached_at_ms: now_ms(),
        switch_view_mode: true,
    })?;
    let _ = http_call(
        addr,
        Method::POST,
        &format!("/v1/sessions/{sid}/attach"),
        Some(attach_req),
        Some(&token),
    )
    .await?;

    let to_geek = serde_json::to_vec(&SwitchViewModeRequest {
        view_mode: ViewMode::GeekTui,
    })?;
    let _ = http_call(
        addr,
        Method::POST,
        &format!("/v1/sessions/{sid}/view-mode"),
        Some(to_geek),
        Some(&token),
    )
    .await?;

    let mut sse_saw_geek = false;
    while let Ok(Ok(ev)) = timeout(Duration::from_millis(120), rx.recv()).await {
        if matches!(
            ev,
            BridgeEvent::ViewModeSwitched {
                view_mode: ViewMode::GeekTui,
                ..
            }
        ) {
            sse_saw_geek = true;
            break;
        }
    }

    let to_studio = serde_json::to_vec(&SwitchViewModeRequest {
        view_mode: ViewMode::Studio,
    })?;
    let _ = http_call(
        addr,
        Method::POST,
        &format!("/v1/sessions/{sid}/view-mode"),
        Some(to_studio),
        Some(&token),
    )
    .await?;

    let tui_req = serde_json::to_vec(&OpenTuiRequest {
        session_id: sid.to_string(),
    })?;
    let tui_res_raw = http_call(
        addr,
        Method::POST,
        "/desktop/open-tui",
        Some(tui_req),
        Some(&token),
    )
    .await?;
    let tui_res: OpenTuiResponse = serde_json::from_slice(&tui_res_raw.1)?;

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&temp_dir);

    Ok(serde_json::json!({
        "ok": ui_assets_ok && health["ok"].as_bool().unwrap_or(false) && sse_saw_geek && tui_res.ok,
        "ui_assets_ok": ui_assets_ok,
        "shell_kind": meta.shell_kind,
        "shell_detected": meta.shell_detected,
        "tui_binary_detected": meta.tui_binary_detected,
        "engine_online": engine_online,
        "engine_pid": engine_pid,
        "view_mode_roundtrip": "studio -> geek_tui -> studio",
        "sse_received": sse_saw_geek,
        "open_tui_preview": tui_res.command_preview,
    }))
}
