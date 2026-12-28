#![forbid(unsafe_code)]

//! Pure-Rust dual-mode desktop workbench server and optional native shell launcher for **Axon Soma**.

pub mod assets;
mod launcher;
pub mod security;
mod security_csp;
mod server;
pub mod supervisor;
#[cfg(feature = "embedded-bridge")]
pub mod v022_commands;
#[cfg(feature = "embedded-bridge")]
mod v022_http;

#[cfg(all(test, feature = "embedded-bridge"))]
mod tests;

pub use axon_protocol::{
    EngineOverviewResponse, STANDALONE_POOL_LABEL, redact_diagnostics_text, redact_endpoint_url,
};
pub use launcher::*;
pub use security::{
    ATTACHMENT_MAX_BODY_BYTES, DEFAULT_MAX_BODY_BYTES, SESSION_COOKIE_NAME, TOKEN_HEADER_NAME,
    WINDOW_EVENT_MAX_BODY_BYTES,
};
pub use server::*;
pub use supervisor::*;
#[cfg(feature = "embedded-bridge")]
pub use v022_commands::*;

use std::path::PathBuf;
#[cfg(feature = "embedded-bridge")]
use std::sync::Arc;

use serde::{Deserialize, Serialize};
#[cfg(feature = "embedded-bridge")]
use soma_core::{SessionBridge, SomaError};
use thiserror::Error;
use url::Url;

/// Crate version matching `Cargo.toml`.
pub const SOMA_DESKTOP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default loopback port when attaching to an external `soma-core` bridge.
pub const DEFAULT_ATTACHED_DESKTOP_PORT: u16 = 4781;

/// Errors produced by the desktop workbench server, proxy, or shell launcher.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DesktopError {
    #[error("bridge error: {0}")]
    Bridge(String),

    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("non-loopback host forbidden: {0}")]
    NonLoopbackForbidden(String),

    #[error("invalid request: {0}")]
    InvalidRequest(String),

    #[error("payload too large: {0}")]
    PayloadTooLarge(String),

    #[error("desktop I/O error: {0}")]
    Io(String),

    #[error("upstream bridge error: {0}")]
    Upstream(String),

    #[error("desktop launcher error: {0}")]
    Launcher(String),
}

#[cfg(feature = "embedded-bridge")]
impl From<SomaError> for DesktopError {
    fn from(err: SomaError) -> Self {
        match err {
            SomaError::NonLoopbackBindForbidden(host) => Self::NonLoopbackForbidden(host),
            SomaError::InvalidRequest(msg) => Self::InvalidRequest(msg),
            other => Self::Bridge(other.to_string()),
        }
    }
}

/// Backing session bridge mode for the desktop server.
#[derive(Debug, Clone)]
pub enum DesktopBackend {
    /// Runs an in-process `soma-core` [`SessionBridge`] directly inside the desktop server.
    #[cfg(feature = "embedded-bridge")]
    Embedded(Arc<SessionBridge>),
    /// Proxies `/health` and `/v1/*` (including streaming SSE) to an external loopback `soma-core`.
    Attached { bridge_url: Url },
}

/// Configuration for starting the loopback desktop HTTP/1.1 + SSE server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopServerConfig {
    pub host: String,
    pub port: u16,
    pub engine_url: Option<String>,
    pub data_dir: PathBuf,
}

/// Runtime metadata exposed at `GET /desktop/meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopMeta {
    pub app: String,
    pub version: String,
    pub license: String,
    pub mode: String,
    pub bridge_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_url: Option<String>,
    pub shell_kind: String,
    pub shell_detected: bool,
    pub tui_binary_detected: bool,
}

/// Request payload for `POST /desktop/open-tui`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTuiRequest {
    pub session_id: String,
}

/// Response payload for `POST /desktop/open-tui`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTuiResponse {
    pub ok: bool,
    pub session_id: String,
    pub bridge_url: String,
    pub command_preview: String,
    pub spawned: bool,
}

/// Redacted diagnostic bundle returned by `GET /desktop/diagnostics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticsResponse {
    pub ok: bool,
    pub report_markdown: String,
    pub diagnostics: serde_json::Value,
}

/// Strategy trait for launching or dry-running the sibling native `soma-tui` terminal.
pub trait TuiSpawner: Send + Sync + std::fmt::Debug {
    /// Launches (or previews) a native `soma-tui` instance attached to `bridge_url` and `session_id`.
    fn spawn_tui(
        &self,
        bridge_url: &str,
        session_id: &str,
    ) -> Result<OpenTuiResponse, DesktopError>;

    /// Reports whether a usable `soma-tui` binary appears to be available.
    fn tui_binary_detected(&self) -> bool;
}

/// Validates that a URL uses loopback `http://`.
pub fn parse_loopback_http_url(raw: &str) -> Result<Url, DesktopError> {
    let parsed = Url::parse(raw.trim())
        .map_err(|err| DesktopError::InvalidUrl(format!("invalid URL '{raw}': {err}")))?;
    if parsed.scheme() != "http" {
        return Err(DesktopError::InvalidUrl(format!(
            "unsupported scheme '{}'; loopback http is required",
            parsed.scheme()
        )));
    }
    match parsed.host_str() {
        Some("127.0.0.1" | "::1" | "[::1]" | "localhost") => Ok(parsed),
        Some(host) => Err(DesktopError::NonLoopbackForbidden(host.to_string())),
        None => Err(DesktopError::InvalidUrl("URL missing host".to_string())),
    }
}

/// Validates a session identifier to prevent path traversal or shell argument injection.
pub fn validate_desktop_session_id(session_id: &str) -> Result<(), DesktopError> {
    if session_id.is_empty() || session_id.len() > 128 {
        return Err(DesktopError::InvalidRequest(
            "session_id must be 1..=128 characters".to_string(),
        ));
    }
    if !session_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(DesktopError::InvalidRequest(format!(
            "session_id '{session_id}' contains disallowed characters"
        )));
    }
    if session_id == "." || session_id == ".." || session_id.contains("..") {
        return Err(DesktopError::InvalidRequest(format!(
            "session_id '{session_id}' must not contain '..'"
        )));
    }
    Ok(())
}
