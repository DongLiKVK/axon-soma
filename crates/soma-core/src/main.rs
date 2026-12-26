#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use axon_budget::BudgetLimits;
use axon_protocol::PROTOCOL_VERSION;
use clap::{Parser, Subcommand};
use soma_core::headless::{
    HeadlessOutputFormat, HeadlessRunArgs, execute_headless_run, format_report,
};
use soma_core::{
    AxonEngineClient, AxonEngineConfig, BridgeConfig, BridgeServerConfig, DEFAULT_AXON_ENGINE_URL,
    DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT, SOMA_CORE_VERSION, SessionBridge,
    start_bridge_server,
};

#[derive(Debug, Parser)]
#[command(name = "soma-core", about = "Axon Soma local session bridge daemon")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the loopback-only HTTP/1.1 + SSE local session bridge.
    Serve {
        #[arg(long, default_value = DEFAULT_BRIDGE_HOST)]
        host: String,
        #[arg(long, default_value_t = DEFAULT_BRIDGE_PORT)]
        port: u16,
        #[arg(long, default_value = ".soma")]
        data_dir: PathBuf,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
        engine_url: String,
        #[arg(long)]
        no_engine: bool,
    },
    /// Probe the connected `axon-rs` compute engine daemon and print a concise JSON summary.
    EngineStatus {
        #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
        engine_url: String,
    },
    /// Execute a single non-interactive headless turn for benchmarks or CI.
    Run(Box<HeadlessRunArgs>),
    /// Print build, protocol, and license identity as JSON.
    Version,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run_cli().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("soma-core error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Run(args) => {
            let format = args.output_format;
            let report = execute_headless_run(*args).await;
            let formatted = format_report(&report, format);
            println!("{formatted}");
            if !report.ok
                && let Some(ref err) = report.error
                && format != HeadlessOutputFormat::Text
            {
                eprintln!("soma-core run failed (exit {}): {err}", report.exit_code);
            }
            let code = u8::try_from(report.exit_code).unwrap_or(1);
            Ok(ExitCode::from(code))
        }
        Command::Version => {
            let payload = serde_json::json!({
                "name": "axon-soma",
                "version": SOMA_CORE_VERSION,
                "protocol_version": PROTOCOL_VERSION,
                "license": "LicenseRef-MITNC-1.1",
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::EngineStatus { engine_url } => {
            let client = AxonEngineClient::new(AxonEngineConfig {
                base_url: engine_url,
                mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
                ..AxonEngineConfig::default()
            })?;
            let health = client.health().await?;
            let status = client.status().await?;
            let summary = serde_json::json!({
                "ok": health.ok && status.ok,
                "mode": status.mode,
                "port": status.port,
                "pid": status.pid,
                "writer_enabled": status.writer_enabled,
                "free_readonly_idle": status.free_readonly_idle,
                "free_writer_idle": status.free_writer_idle,
                "healthy_free_writer_idle": status.healthy_free_writer_idle,
                "active_jobs": status.active_jobs,
                "running_jobs": status.running_jobs,
                "queued_jobs": status.queued_jobs,
            });
            println!("{}", serde_json::to_string_pretty(&summary)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Serve {
            host,
            port,
            data_dir,
            workspace,
            engine_url,
            no_engine,
        } => {
            let server_cfg = BridgeServerConfig { host, port };
            server_cfg.validate_loopback()?;
            let engine = if no_engine {
                None
            } else {
                Some(AxonEngineConfig {
                    base_url: engine_url,
                    mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
                    ..AxonEngineConfig::default()
                })
            };
            let bridge = SessionBridge::open(BridgeConfig {
                data_dir,
                workspace_root: workspace,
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
    }
}
