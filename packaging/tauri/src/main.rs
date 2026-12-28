#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

//! Tauri v2 desktop wrapper for **Axon Soma**.
//!
//! Starts the pure-Rust loopback `soma-desktop` server (either embedded `soma-core`
//! or attached to an external loopback bridge via `SOMA_BRIDGE_URL`) and hosts it
//! inside a native WebView2/WebKit window with single-instance protection and
//! graceful `WindowLifecycle`-driven backend teardown.

mod diagnostics;

use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axon_budget::BudgetLimits;
use soma_core::{
    AxonEngineConfig, BridgeConfig, DEFAULT_AXON_ENGINE_URL, DEFAULT_BRIDGE_HOST,
    DEFAULT_BRIDGE_PORT, SessionBridge,
};
use soma_desktop::{
    DEFAULT_ATTACHED_DESKTOP_PORT, DesktopBackend, DesktopServerConfig, DesktopServerHandle,
    DesktopSupervisor, NativeTuiSpawner, TuiSpawner, parse_loopback_http_url, start_desktop_server,
};
use tauri::{Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent};

const LIFECYCLE_GRACE_PERIOD: Duration = Duration::from_millis(1200);
const LIFECYCLE_STALE_AFTER: Duration = Duration::from_secs(12);
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

struct BackendGuard {
    supervisor: Arc<DesktopSupervisor>,
    server: Arc<DesktopServerHandle>,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

impl BackendGuard {
    fn shutdown(&self) {
        let _ = self.supervisor.shutdown_and_reap("tauri host exit");
        self.server.abort();
        if let Ok(mut slot) = self.runtime.lock()
            && let Some(rt) = slot.take()
        {
            rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_flag_true(key: &str) -> bool {
    matches!(
        env_non_empty(key).as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn resolve_data_dir(app: &tauri::App) -> PathBuf {
    if let Some(raw) = env_non_empty("SOMA_DATA_DIR") {
        return PathBuf::from(raw);
    }
    app.path()
        .app_local_data_dir()
        .map(|dir| dir.join("soma"))
        .unwrap_or_else(|_| env::temp_dir().join("axon-soma"))
}

fn resolve_workspace_root(app: &tauri::App, data_dir: &PathBuf) -> PathBuf {
    if let Some(raw) = env_non_empty("SOMA_WORKSPACE") {
        return PathBuf::from(raw);
    }
    app.path().home_dir().unwrap_or_else(|_| data_dir.clone())
}

fn build_backend_and_port(
    data_dir: &PathBuf,
    workspace_root: &PathBuf,
) -> Result<(DesktopBackend, u16, Option<String>), Box<dyn std::error::Error>> {
    let attached_url = env_non_empty("SOMA_BRIDGE_URL");
    let explicit_port = env_non_empty("SOMA_PORT")
        .map(|raw| raw.parse::<u16>())
        .transpose()?;
    let engine_url = if env_flag_true("SOMA_NO_ENGINE") {
        None
    } else {
        Some(
            env_non_empty("SOMA_ENGINE_URL").unwrap_or_else(|| DEFAULT_AXON_ENGINE_URL.to_string()),
        )
    };

    if let Some(raw_url) = attached_url {
        let bridge_url = parse_loopback_http_url(&raw_url)?;
        let port = explicit_port.unwrap_or(DEFAULT_ATTACHED_DESKTOP_PORT);
        return Ok((DesktopBackend::Attached { bridge_url }, port, engine_url));
    }

    let engine = engine_url.as_ref().map(|base_url| AxonEngineConfig {
        base_url: base_url.clone(),
        mcp_token: env_non_empty("AXON_MCP_TOKEN"),
        ..AxonEngineConfig::default()
    });
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.clone(),
        workspace_root: Some(workspace_root.clone()),
        gateway: None,
        engine,
        budget_limits: BudgetLimits::default(),
    })?
    .into_shared();
    let port = explicit_port.unwrap_or(DEFAULT_BRIDGE_PORT);
    Ok((DesktopBackend::Embedded(bridge), port, engine_url))
}

fn start_loopback_server(
    runtime: &tokio::runtime::Runtime,
    backend: DesktopBackend,
    preferred_port: u16,
    engine_url: Option<String>,
    data_dir: PathBuf,
) -> Result<Arc<DesktopServerHandle>, Box<dyn std::error::Error>> {
    let spawner: Arc<dyn TuiSpawner> = Arc::new(NativeTuiSpawner);
    let primary_cfg = DesktopServerConfig {
        host: DEFAULT_BRIDGE_HOST.to_string(),
        port: preferred_port,
        engine_url: engine_url.clone(),
        data_dir: data_dir.clone(),
    };
    let handle = match runtime.block_on(start_desktop_server(
        backend.clone(),
        Arc::clone(&spawner),
        primary_cfg,
    )) {
        Ok(h) => h,
        Err(_err) if preferred_port != 0 => {
            let fallback_cfg = DesktopServerConfig {
                host: DEFAULT_BRIDGE_HOST.to_string(),
                port: 0,
                engine_url,
                data_dir,
            };
            runtime.block_on(start_desktop_server(backend, spawner, fallback_cfg))?
        }
        Err(err) => return Err(Box::new(err)),
    };
    Ok(Arc::new(handle))
}

fn main() {
    // TODO(w1f-followup): plug in tauri-plugin-updater, tauri-plugin-deep-link, and tray-icon
    // once approved for packaging/tauri/Cargo.toml offline lockfile updates.
    let app = tauri::Builder::default()
        // Must be registered first so secondary launches focus the existing window immediately.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .setup(|app| {
            let data_dir = resolve_data_dir(app);
            std::fs::create_dir_all(&data_dir)?;
            if let Some(prev_crash) = diagnostics::latest_crash_log(&data_dir) {
                eprintln!(
                    "[axon-soma] previous crash report available: {}",
                    prev_crash.display()
                );
            }
            diagnostics::install_panic_hook(data_dir.clone());
            let supervisor = Arc::new(DesktopSupervisor::open(data_dir.clone())?);
            if let Ok(report) = supervisor.inspect_reopen_state()
                && report.requires_confirmation
            {
                eprintln!(
                    "[axon-soma] recovery confirmation required before resuming ({} pending finding(s), conflicts={})",
                    report.findings.len(),
                    report.has_conflicts
                );
            }
            let workspace_root = resolve_workspace_root(app, &data_dir);

            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let (backend, preferred_port, engine_url) =
                build_backend_and_port(&data_dir, &workspace_root)?;
            let server =
                start_loopback_server(&runtime, backend, preferred_port, engine_url, data_dir)?;
            let base_url = server.base_url();

            let watchdog_supervisor = Arc::clone(&supervisor);
            let watchdog_server = Arc::clone(&server);
            let watchdog_app = app.handle().clone();
            runtime.spawn(async move {
                watchdog_server
                    .wait_for_all_windows_closed(LIFECYCLE_GRACE_PERIOD, LIFECYCLE_STALE_AFTER)
                    .await;
                let _ = watchdog_supervisor.shutdown_and_reap("tauri windows closed");
                watchdog_server.abort();
                watchdog_app.exit(0);
            });

            app.manage(BackendGuard {
                supervisor,
                server,
                runtime: Mutex::new(Some(runtime)),
            });

            let win_cfg = app.config().app.windows.first();
            let title = win_cfg.map_or("Axon Soma", |w| w.title.as_str());
            let width = win_cfg.map_or(1440.0, |w| w.width);
            let height = win_cfg.map_or(920.0, |w| w.height);
            let min_width = win_cfg.and_then(|w| w.min_width).unwrap_or(848.0);
            let min_height = win_cfg.and_then(|w| w.min_height).unwrap_or(600.0);
            let resizable = win_cfg.map_or(true, |w| w.resizable);

            let parsed_url = Url::parse(&base_url)?;
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(parsed_url))
                .title(title)
                .inner_size(width, height)
                .min_inner_size(min_width, min_height)
                .resizable(resizable)
                .build()?;

            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                if env_flag_true("SOMA_CLOSE_TO_BACKGROUND") {
                    api.prevent_close();
                    let _ = window.hide();
                    return;
                }
                if let Some(backend) = window.app_handle().try_state::<BackendGuard>() {
                    backend.server.notify_window_closed(window.label());
                }
            }
            WindowEvent::Destroyed => {
                if let Some(backend) = window.app_handle().try_state::<BackendGuard>() {
                    backend.server.notify_window_closed(window.label());
                    let has_other_windows = window
                        .app_handle()
                        .webview_windows()
                        .keys()
                        .any(|label| label != window.label());
                    if !has_other_windows {
                        backend.shutdown();
                        window.app_handle().exit(0);
                    }
                }
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("error while building Axon Soma Tauri desktop shell");

    app.run(|app_handle, event| {
        if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit)
            && let Some(backend) = app_handle.try_state::<BackendGuard>()
        {
            backend.shutdown();
        }
    });
}
