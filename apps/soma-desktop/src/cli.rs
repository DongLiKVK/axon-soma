#[cfg(feature = "embedded-bridge")]
use std::net::SocketAddr;
use std::path::PathBuf;
#[cfg(feature = "embedded-bridge")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "embedded-bridge")]
use axon_budget::BudgetLimits;
use clap::Parser;
#[cfg(feature = "embedded-bridge")]
use http::header::{CONTENT_TYPE, HOST};
#[cfg(feature = "embedded-bridge")]
use http::{Method, Request};
#[cfg(feature = "embedded-bridge")]
use http_body_util::{BodyExt, Full};
#[cfg(feature = "embedded-bridge")]
use hyper::body::Bytes;
#[cfg(feature = "embedded-bridge")]
use hyper::client::conn::http1;
#[cfg(feature = "embedded-bridge")]
use hyper_util::rt::TokioIo;
#[cfg(feature = "embedded-bridge")]
use soma_core::{
    AxonEngineConfig, BridgeConfig, DEFAULT_AXON_ENGINE_URL, DEFAULT_BRIDGE_HOST,
    DEFAULT_BRIDGE_PORT, SessionBridge,
};
use soma_desktop::{DEFAULT_ATTACHED_DESKTOP_PORT, DesktopBackend, parse_loopback_http_url};
#[cfg(feature = "embedded-bridge")]
use tokio::net::TcpStream;

#[cfg(not(feature = "embedded-bridge"))]
pub(crate) const DEFAULT_BRIDGE_HOST: &str = "127.0.0.1";
#[cfg(not(feature = "embedded-bridge"))]
pub(crate) const DEFAULT_AXON_ENGINE_URL: &str = "http://127.0.0.1:4771";

#[derive(Debug, Parser)]
#[command(
    name = "soma-desktop",
    about = "Axon Soma dual-mode desktop workbench (Studio + Geek TUI)"
)]
pub(crate) struct Cli {
    #[arg(long, default_value = DEFAULT_BRIDGE_HOST)]
    pub(crate) host: String,
    #[arg(long)]
    pub(crate) port: Option<u16>,
    #[arg(long)]
    pub(crate) bridge_url: Option<String>,
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    pub(crate) engine_url: String,
    #[arg(long)]
    pub(crate) no_engine: bool,
    #[arg(long, default_value = ".soma")]
    pub(crate) data_dir: PathBuf,
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    #[arg(long, default_value = "default")]
    pub(crate) session: String,
    #[arg(long)]
    pub(crate) no_launch: bool,
    #[arg(long)]
    pub(crate) auto_exit: bool,
    #[arg(long)]
    pub(crate) check: bool,

    #[arg(long)]
    pub(crate) native_ticket: Option<std::path::PathBuf>,
    #[arg(long, default_value = "auto", value_parser = ["auto", "native", "edge"])]
    pub(crate) shell: String,
}

#[cfg(feature = "embedded-bridge")]
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn build_backend(
    cli: &Cli,
) -> Result<(DesktopBackend, u16), Box<dyn std::error::Error>> {
    if let Some(raw_url) = &cli.bridge_url {
        let bridge_url = parse_loopback_http_url(raw_url)?;
        let port = cli.port.unwrap_or(DEFAULT_ATTACHED_DESKTOP_PORT);
        return Ok((DesktopBackend::Attached { bridge_url }, port));
    }

    build_embedded_backend(cli)
}

#[cfg(feature = "embedded-bridge")]
fn build_embedded_backend(cli: &Cli) -> Result<(DesktopBackend, u16), Box<dyn std::error::Error>> {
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

#[cfg(not(feature = "embedded-bridge"))]
fn build_embedded_backend(_cli: &Cli) -> Result<(DesktopBackend, u16), Box<dyn std::error::Error>> {
    Err("this thin-client soma-desktop build omits 'embedded-bridge'; pass --bridge-url http://127.0.0.1:4780".into())
}

#[cfg(feature = "embedded-bridge")]
const HTTP_CALL_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(feature = "embedded-bridge")]
pub(crate) async fn http_call(
    addr: SocketAddr,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
    auth_token: Option<&str>,
) -> Result<(u16, Bytes), Box<dyn std::error::Error>> {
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

    tokio::time::timeout(HTTP_CALL_TIMEOUT, async move {
        let stream = TcpStream::connect(addr).await?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io).await?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let resp = sender.send_request(req).await?;
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect().await?.to_bytes();
        drop(sender);
        conn_task.abort();
        Ok::<_, Box<dyn std::error::Error>>((status, bytes))
    })
    .await
    .map_err(|_| -> Box<dyn std::error::Error> {
        format!(
            "HTTP request to {addr} timed out after {}s",
            HTTP_CALL_TIMEOUT.as_secs()
        )
        .into()
    })?
}

#[cfg(all(test, feature = "embedded-bridge"))]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use soma_desktop::{DesktopServerConfig, DryRunTuiSpawner, start_desktop_server};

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

            crate::wait_for_desktop_exit(
                &handle,
                Duration::from_millis(120),
                Duration::from_secs(5),
            )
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
                native_ticket: None,
                shell: "auto".to_string(),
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

#[path = "session.rs"]
mod session;

pub(crate) fn parse_or_ticket() -> Result<Cli, Box<dyn std::error::Error>> {
    use std::path::{Component, PathBuf, Prefix};

    let cli = Cli::parse();
    let Some(path) = cli.native_ticket.as_deref() else {
        return Ok(cli);
    };

    let approved = option_env!("AXON_TICKET_SPOOL")
        .ok_or("native tickets require a spool approved at build time")?;
    if path.as_os_str() != std::ffi::OsStr::new(approved) {
        return Err("--native-ticket must exactly match the approved spool".into());
    }
    if !path.is_absolute() || approved.starts_with("//") || approved.starts_with(r"\\") {
        return Err("--native-ticket requires an absolute local path (no UNC)".into());
    }

    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) if matches!(prefix.kind(), Prefix::Disk(_)) => {
                current.push(component.as_os_str());
                continue;
            }
            Component::RootDir | Component::Normal(_) => current.push(component.as_os_str()),
            _ => return Err("invalid native ticket spool component".into()),
        }
        let metadata = std::fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("native ticket spool requires real directories without symlinks".into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err("native ticket spool cannot traverse reparse points".into());
            }
        }
    }
    session::run(path, &cli.session)?;
    std::process::exit(0)
}
