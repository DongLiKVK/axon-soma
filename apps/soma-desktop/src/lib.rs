#![forbid(unsafe_code)]

//! Pure-Rust dual-mode desktop workbench server and native shell launcher for **Axon Soma**.

pub mod assets;
mod launcher;
pub mod security;
mod server;

#[cfg(test)]
mod tests;

pub use launcher::*;
pub use security::{
    ATTACHMENT_MAX_BODY_BYTES, DEFAULT_MAX_BODY_BYTES, SESSION_COOKIE_NAME, TOKEN_HEADER_NAME,
    WINDOW_EVENT_MAX_BODY_BYTES,
};
pub use server::*;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use soma_core::{SessionBridge, SomaError};
use thiserror::Error;
use url::Url;

/// Crate version matching `Cargo.toml`.
pub const SOMA_DESKTOP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default loopback port when attaching to an external `soma-core` bridge.
pub const DEFAULT_ATTACHED_DESKTOP_PORT: u16 = 4781;

/// Calm standalone label shown when the optional `:4771` Axon compute pool is not running.
pub const STANDALONE_POOL_LABEL: &str = "独立单机模式（可选接入 Axon 算力池）";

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

/// Calm HTTP-200 overview returned by `GET /desktop/engine-overview`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineOverviewResponse {
    pub available: bool,
    pub mode: String,
    pub label: String,
    pub engine_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm: Option<serde_json::Value>,
}

/// Redacted diagnostic bundle returned by `GET /desktop/diagnostics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticsResponse {
    pub ok: bool,
    pub report_markdown: String,
    pub diagnostics: serde_json::Value,
}

/// Redacts common API keys, bearer tokens, private/link-local/CGNAT IPs, and user home path names.
#[must_use]
pub fn redact_diagnostics_text(input: &str) -> String {
    let pass1 = redact_secret_values(input);
    let pass2 = redact_home_paths(&pass1);
    redact_private_ips(&pass2)
}

/// Redacts userinfo, query parameters, loopback addresses, and private IPs from an endpoint URL.
#[must_use]
pub fn redact_endpoint_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return redact_diagnostics_text(trimmed);
    };
    let scheme = parsed.scheme();
    let host_repr = match parsed.host_str() {
        Some(h) => {
            let unbracketed = h.trim_matches(['[', ']']);
            if matches!(unbracketed, "127.0.0.1" | "::1" | "localhost") {
                "loopback".to_string()
            } else if is_private_ip_str(unbracketed) {
                "[REDACTED_PRIVATE_IP]".to_string()
            } else {
                unbracketed.to_string()
            }
        }
        None => "unknown".to_string(),
    };
    let port_repr = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
    let path = parsed.path();
    let path_repr = if path == "/" { "" } else { path };
    format!("{scheme}://{host_repr}{port_repr}{path_repr}")
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn redact_secret_values(input: &str) -> String {
    let mut out = redact_prefixed_tokens(input);
    for marker in [
        "bearer ",
        "api_key=",
        "api_key:",
        "api-key:",
        "x-api-key:",
        "x-goog-api-key:",
        "token=",
    ] {
        out = redact_after_case_insensitive_marker(&out, marker);
    }
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        concat!("sk", "-"),
        concat!("sk", "_"),
        concat!("AI", "za"),
        concat!("gh", "p_"),
        concat!("gh", "o_"),
        concat!("gh", "u_"),
        concat!("gh", "s_"),
        concat!("gh", "r_"),
        concat!("github_", "pat_"),
        concat!("xo", "xb-"),
        concat!("xo", "xp-"),
        concat!("xo", "xa-"),
        concat!("xo", "xr-"),
        concat!("xo", "xe-"),
        concat!("AK", "IA"),
        concat!("AS", "IA"),
        concat!("md", "cg1."),
        concat!("tk", "_"),
    ];
    let mut result = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let prev_is_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let mut matched = false;
        if !prev_is_word {
            for prefix in PREFIXES {
                if bytes[i..].len() >= prefix.len()
                    && bytes[i..i + prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
                {
                    let mut end = i + prefix.len();
                    while end < bytes.len() && is_token_char(bytes[end]) {
                        end += 1;
                    }
                    if end > i + prefix.len() {
                        result.push_str("[REDACTED_SECRET]");
                        i = end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            let ch = input[i..].chars().next().unwrap_or('\0');
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result
}

fn redact_after_case_insensitive_marker(input: &str, marker_lower: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mlen = marker_lower.len();
    let mut i = 0;
    while i < bytes.len() {
        if i + mlen <= bytes.len()
            && bytes[i..i + mlen].eq_ignore_ascii_case(marker_lower.as_bytes())
        {
            out.push_str(&input[i..i + mlen]);
            i += mlen;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'"' | b'\'') {
                out.push(bytes[i] as char);
                i += 1;
            }
            let start = i;
            while i < bytes.len() && is_token_char(bytes[i]) {
                i += 1;
            }
            if i > start {
                out.push_str("[REDACTED_SECRET]");
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_home_paths(input: &str) -> String {
    let mut out = input.to_string();
    for prefix in ["C:\\Users\\", "C:/Users/", "/Users/", "/home/"] {
        out = redact_single_home_prefix(&out, prefix);
    }
    out
}

fn redact_single_home_prefix(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lower_prefix = prefix.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let plen = prefix.len();
    let mut i = 0;
    while i < bytes.len() {
        if i + plen <= bytes.len()
            && bytes[i..i + plen].eq_ignore_ascii_case(lower_prefix.as_bytes())
        {
            let mut end = i + plen;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b'\\' | b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b',' | b';' | b')'
                )
            {
                end += 1;
            }
            if end > i + plen {
                out.push('~');
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_private_ip_str(host: &str) -> bool {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => is_private_ipv4(v4),
            std::net::IpAddr::V6(v6) => {
                let segs = v6.segments();
                (segs[0] & 0xfe00) == 0xfc00 || (segs[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

fn is_private_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
        || (a == 100 && (64..=127).contains(&b))
}

fn redact_private_ips(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Check private IPv6 prefixes (fe80::..., fc00::..., fdxx::...)
        let prev_is_hex = i > 0 && (bytes[i - 1].is_ascii_hexdigit() || bytes[i - 1] == b':');
        if !prev_is_hex
            && i + 5 <= bytes.len()
            && (bytes[i..i + 4].eq_ignore_ascii_case(b"fe80")
                || bytes[i..i + 4].eq_ignore_ascii_case(b"fc00")
                || (bytes[i..i + 2].eq_ignore_ascii_case(b"fd")
                    && bytes[i + 2].is_ascii_hexdigit()
                    && bytes[i + 3].is_ascii_hexdigit()))
            && bytes[i + 4] == b':'
        {
            let mut end = i;
            while end < bytes.len() && (bytes[end].is_ascii_hexdigit() || bytes[end] == b':') {
                end += 1;
            }
            let cand = &input[i..end];
            if cand.contains("::") || cand.matches(':').count() >= 2 {
                out.push_str("[REDACTED_PRIVATE_IP]");
                i = end;
                continue;
            }
        }
        // Check private IPv4 addresses
        let prev_is_digit_or_dot = i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.');
        if !prev_is_digit_or_dot && bytes[i].is_ascii_digit() {
            let mut end = i;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
                end += 1;
            }
            let cand = &input[i..end];
            if let Ok(v4) = cand.parse::<std::net::Ipv4Addr>()
                && is_private_ipv4(v4)
            {
                out.push_str("[REDACTED_PRIVATE_IP]");
                i = end;
                continue;
            }
            out.push_str(cand);
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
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
