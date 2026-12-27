#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use clap::Parser;
use http::header::{CONTENT_TYPE, HOST};
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use soma_core::{
    AttachClientRequest, AxonEngineConfig, BridgeConfig, BridgeEvent, CreateSessionRequest,
    DEFAULT_AXON_ENGINE_URL, DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT, SessionBridge,
    SwitchViewModeRequest, ViewMode,
};
use soma_desktop::{
    AppWindowSpec, DEFAULT_ATTACHED_DESKTOP_PORT, DesktopBackend, DesktopMeta, DesktopServerConfig,
    DryRunTuiSpawner, NativeTuiSpawner, OpenTuiRequest, OpenTuiResponse, TuiSpawner,
    launch_app_window_child, parse_loopback_http_url, start_desktop_server,
};
use tokio::net::TcpStream;
use tokio::time::timeout;

#[derive(Debug, Parser)]
#[command(
    name = "soma-desktop",
    about = "Axon Soma dual-mode desktop workbench (Studio + Geek TUI)"
)]
struct Cli {
    #[arg(long, default_value = DEFAULT_BRIDGE_HOST)]
    host: String,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    bridge_url: Option<String>,
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    engine_url: String,
    #[arg(long)]
    no_engine: bool,
    #[arg(long, default_value = ".soma")]
    data_dir: PathBuf,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long, default_value = "default")]
    session: String,
    #[arg(long)]
    no_launch: bool,
    #[arg(long)]
    auto_exit: bool,
    #[arg(long)]
    check: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if cli.check {
        let report = run_headless_check(&cli).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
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
    handle.shutdown();
    Ok(())
}

/// Waits for either all desktop windows to close (or go stale) OR a non-empty stdin line.
/// Uses a detached OS thread instead of `tokio::task::spawn_blocking` so Tokio runtime drop
/// never hangs waiting on a blocked `stdin().read_line()` kernel call.
async fn wait_for_desktop_exit(
    handle: &soma_desktop::DesktopServerHandle,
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

fn build_backend(cli: &Cli) -> Result<(DesktopBackend, u16), Box<dyn std::error::Error>> {
    if let Some(raw_url) = &cli.bridge_url {
        let bridge_url = parse_loopback_http_url(raw_url)?;
        let port = cli.port.unwrap_or(DEFAULT_ATTACHED_DESKTOP_PORT);
        return Ok((DesktopBackend::Attached { bridge_url }, port));
    }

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
        data_dir: cli.data_dir.clone(),
        workspace_root: cli.workspace.clone(),
        gateway: None,
        engine,
        budget_limits: BudgetLimits::default(),
    })?;
    bridge.set_require_axon_engine_for_subagents(true);
    let bridge = bridge.into_shared();
    let port = cli.port.unwrap_or(DEFAULT_BRIDGE_PORT);
    Ok((DesktopBackend::Embedded(bridge), port))
}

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
        budget_limits: BudgetLimits::default(),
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

    let session_id = cli.session.as_str();
    let create_req = serde_json::to_vec(&CreateSessionRequest {
        session_id: session_id.to_string(),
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
        &format!("/v1/sessions/{session_id}/attach"),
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
        &format!("/v1/sessions/{session_id}/view-mode"),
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
        &format!("/v1/sessions/{session_id}/view-mode"),
        Some(to_studio),
        Some(&token),
    )
    .await?;

    let tui_req = serde_json::to_vec(&OpenTuiRequest {
        session_id: session_id.to_string(),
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

async fn http_call(
    addr: std::net::SocketAddr,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
    auth_token: Option<&str>,
) -> Result<(u16, Bytes), Box<dyn std::error::Error>> {
    let stream = TcpStream::connect(addr).await?;
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, addr.to_string());
    if let Some(token) = auth_token {
        builder = builder.header(soma_desktop::TOKEN_HEADER_NAME, token);
    }
    let payload = if let Some(raw) = body {
        builder = builder.header(CONTENT_TYPE, "application/json");
        Bytes::from(raw)
    } else {
        Bytes::new()
    };
    let req = builder.body(Full::new(payload))?;
    let resp = sender.send_request(req).await?;
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await?.to_bytes();
    Ok((status, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_for_desktop_exit_does_not_block_runtime_drop() {
        let started = std::time::Instant::now();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let tmp = std::env::temp_dir().join(format!("axon-soma-exit-test-{}", now_ms()));
            let bridge = SessionBridge::open(BridgeConfig {
                data_dir: tmp.clone(),
                workspace_root: Some(tmp.clone()),
                gateway: None,
                engine: None,
                budget_limits: BudgetLimits::default(),
            })
            .expect("open bridge")
            .into_shared();
            let handle = start_desktop_server(
                DesktopBackend::Embedded(bridge),
                Arc::new(DryRunTuiSpawner),
                DesktopServerConfig {
                    host: "127.0.0.1".to_string(),
                    port: 0,
                    engine_url: None,
                    data_dir: tmp.clone(),
                },
            )
            .await
            .expect("start desktop server");
            let addr = handle.addr();
            let token = handle.auth_token().to_string();

            let hb = serde_json::to_vec(&serde_json::json!({ "window_id": "w1" })).unwrap();
            let (st, _) = http_call(
                addr,
                Method::POST,
                "/desktop/heartbeat",
                Some(hb),
                Some(&token),
            )
            .await
            .unwrap();
            assert_eq!(st, 200);
            let cl = serde_json::to_vec(&serde_json::json!({ "window_id": "w1" })).unwrap();
            let (st, _) = http_call(
                addr,
                Method::POST,
                "/desktop/window-closed",
                Some(cl),
                Some(&token),
            )
            .await
            .unwrap();
            assert_eq!(st, 200);

            wait_for_desktop_exit(&handle, Duration::from_millis(120), Duration::from_secs(5))
                .await;
            handle.shutdown();
            let _ = std::fs::remove_dir_all(&tmp);
        });
        drop(rt);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "runtime drop must not hang on blocked stdin thread"
        );
    }

    #[test]
    fn build_backend_enforces_axon_only_subagents_even_with_no_engine() {
        let tmp = std::env::temp_dir().join(format!("axon-soma-axon-only-{}", now_ms()));
        for no_engine in [false, true] {
            let cli = Cli {
                host: DEFAULT_BRIDGE_HOST.to_string(),
                port: Some(0),
                bridge_url: None,
                engine_url: DEFAULT_AXON_ENGINE_URL.to_string(),
                no_engine,
                data_dir: tmp.join(if no_engine { "no-eng" } else { "with-eng" }),
                workspace: Some(tmp.clone()),
                session: "default".to_string(),
                no_launch: true,
                auto_exit: true,
                check: false,
            };
            let (backend, _) = build_backend(&cli).expect("build_backend");
            match backend {
                DesktopBackend::Embedded(bridge) => {
                    assert!(
                        bridge.require_axon_engine_for_subagents(),
                        "expected Axon-only subagent enforcement for no_engine={no_engine}"
                    );
                }
                DesktopBackend::Attached { .. } => panic!("expected embedded backend"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
