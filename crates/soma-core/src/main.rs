#![forbid(unsafe_code)]

use std::path::PathBuf;

use axon_budget::BudgetLimits;
use axon_protocol::PROTOCOL_VERSION;
use clap::{Parser, Subcommand};
use soma_core::{
    BridgeConfig, BridgeServerConfig, DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT, SOMA_CORE_VERSION,
    SessionBridge, start_bridge_server,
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
    },
    /// Print build, protocol, and license identity as JSON.
    Version,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Version => {
            let payload = serde_json::json!({
                "name": "axon-soma",
                "version": SOMA_CORE_VERSION,
                "protocol_version": PROTOCOL_VERSION,
                "license": "AGPL-3.0-only",
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
            Ok(())
        }
        Command::Serve {
            host,
            port,
            data_dir,
        } => {
            let server_cfg = BridgeServerConfig { host, port };
            server_cfg.validate_loopback()?;
            let bridge = SessionBridge::open(BridgeConfig {
                data_dir,
                gateway: None,
                budget_limits: BudgetLimits::default(),
            })?
            .into_shared();
            let handle = start_bridge_server(bridge, server_cfg).await?;
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "name": "axon-soma",
                    "listening": handle.base_url(),
                })
            );
            // Block until stdin closes (no tokio signal feature required).
            let mut buf = String::new();
            let _ = std::io::stdin().read_line(&mut buf);
            handle.shutdown();
            Ok(())
        }
    }
}
