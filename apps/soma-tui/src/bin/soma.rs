#![forbid(unsafe_code)]

use std::process::{Command, ExitCode};

use axon_budget::BudgetLimits;
use axon_protocol::PROTOCOL_VERSION;
use clap::Parser;
use soma_core::cli_router::{SomaCli, SomaRoute, resolve_desktop_binary, resolve_soma_route};
use soma_core::doctor::{DoctorOptions, format_doctor_report_text, run_doctor_report};
use soma_core::headless::{HeadlessOutputFormat, execute_headless_run, format_report};
use soma_core::migrate::{
    ClaudeMigrationOptions, format_migration_report_text, migrate_from_claude,
};
use soma_core::{
    AxonEngineConfig, BridgeConfig, BridgeServerConfig, SOMA_CORE_VERSION, SessionBridge,
    start_bridge_server,
};
use soma_tui::{TuiLaunchOptions, run_tui};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = SomaCli::parse();
    let route = match resolve_soma_route(cli) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("soma error: {msg}");
            return ExitCode::from(5);
        }
    };

    match dispatch(route).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("soma error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(route: SomaRoute) -> Result<ExitCode, Box<dyn std::error::Error>> {
    match route {
        SomaRoute::Tui(opts) => {
            run_tui(TuiLaunchOptions {
                bridge_url: opts.bridge_url,
                engine_url: opts.engine_url,
                no_engine: opts.no_engine,
                data_dir: opts.data_dir,
                workspace: opts.workspace,
                session: opts.session,
                continue_last: opts.continue_last,
                resume: opts.resume,
                embedded: opts.embedded,
                check: opts.check,
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        SomaRoute::Headless(args) => {
            let format = args.output_format;
            let report = execute_headless_run(*args).await;
            println!("{}", format_report(&report, format));
            if !report.ok
                && let Some(ref err) = report.error
                && format != HeadlessOutputFormat::Text
            {
                eprintln!("soma run failed (exit {}): {err}", report.exit_code);
            }
            let code = u8::try_from(report.exit_code).unwrap_or(1);
            Ok(ExitCode::from(code))
        }
        SomaRoute::Desktop(args) => {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
            if let Some(desktop_bin) = resolve_desktop_binary(exe_dir.as_deref()) {
                let status = Command::new(desktop_bin).args(&args.args).status()?;
                let code = status
                    .code()
                    .and_then(|c| u8::try_from(c).ok())
                    .unwrap_or(1);
                Ok(ExitCode::from(code))
            } else {
                eprintln!(
                    "soma-desktop binary was not found alongside `soma`.\n\
                     Install the desktop package from https://github.com/DongLiKVK/axon-soma/releases\n\
                     or build it locally with: cargo build --release -p soma-desktop"
                );
                Ok(ExitCode::from(1))
            }
        }
        SomaRoute::Daemon(args) => {
            let server_cfg = BridgeServerConfig {
                host: args.host,
                port: args.port,
            };
            server_cfg.validate_loopback()?;
            let engine = if args.no_engine {
                None
            } else {
                Some(AxonEngineConfig {
                    base_url: args.engine_url,
                    mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
                    ..AxonEngineConfig::default()
                })
            };
            let bridge = SessionBridge::open(BridgeConfig {
                data_dir: args.data_dir,
                workspace_root: args.workspace,
                gateway: None,
                engine,
                budget_limits: BudgetLimits::default(),
            })?
            .into_shared();
            let engine_configured = bridge.has_engine();
            let handle = start_bridge_server(bridge, server_cfg).await?;
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "name": "axon-soma",
                    "listening": handle.base_url(),
                    "engine_configured": engine_configured,
                })
            );
            let mut buf = String::new();
            let _ = std::io::stdin().read_line(&mut buf);
            handle.shutdown();
            Ok(ExitCode::SUCCESS)
        }
        SomaRoute::Doctor(args) => {
            let workspace = args
                .workspace
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
            let report = run_doctor_report(&DoctorOptions {
                workspace,
                data_dir: args.data_dir,
                engine_url: args.engine_url,
                no_engine: args.no_engine,
                probe_gateway: args.probe_gateway,
            })
            .await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", format_doctor_report_text(&report));
            }
            Ok(ExitCode::SUCCESS)
        }
        SomaRoute::Migrate(args) => {
            let source_dir = args
                .source_dir
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
            let target_workspace = args.workspace.unwrap_or_else(|| source_dir.clone());
            let user_claude_dir = args.user_claude_dir.or_else(|| {
                std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .map(|h| std::path::PathBuf::from(h).join(".claude"))
            });
            let report = migrate_from_claude(&ClaudeMigrationOptions {
                source_dir,
                target_workspace,
                target_data_dir: args.data_dir,
                user_claude_dir,
                apply: args.apply,
            })?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", format_migration_report_text(&report));
            }
            Ok(ExitCode::SUCCESS)
        }
        SomaRoute::Version { json } => {
            let payload = serde_json::json!({
                "name": "axon-soma",
                "version": SOMA_CORE_VERSION,
                "protocol_version": PROTOCOL_VERSION,
                "license": "LicenseRef-MITNC-1.1",
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "axon-soma v{SOMA_CORE_VERSION} (protocol {PROTOCOL_VERSION}, LicenseRef-MITNC-1.1)"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
