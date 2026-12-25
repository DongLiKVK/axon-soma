#![forbid(unsafe_code)]

//! L4 pure-Rust HTTP/1.1 + `rustls` gateway transport, incremental SSE decoder,
//! and 6-probe prompt-cache capability discovery.

mod anthropic;
mod openai;
mod transport;

#[cfg(test)]
mod tests;

pub use openai::OpenAiStreamDelta;
pub use rustls;
pub use tokio_rustls;
pub use transport::*;

use std::fmt;
use std::sync::Arc;

use axon_budget::BudgetError;
use axon_observability::ObservabilityError;
use axon_protocol::{ProtocolError, UsageProvenance};
use rustls::{ClientConfig, RootCertStore};
use thiserror::Error;
use url::Url;

/// Errors produced by gateway configuration, transport, TLS, framing, or protocol checks.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GatewayError {
    #[error("invalid gateway configuration: {0}")]
    InvalidConfig(String),

    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("budget error: {0}")]
    Budget(String),

    #[error("observability error: {0}")]
    Observability(#[from] ObservabilityError),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("tls error: {0}")]
    Tls(String),

    #[error("unexpected HTTP status {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("decode error: {0}")]
    Decode(String),

    #[error("request cancelled")]
    Cancelled,
}

/// Pure-Rust cooperative cancellation token backed by `tokio::sync::watch`.
#[derive(Debug, Clone)]
pub struct CancelToken {
    tx: Arc<tokio::sync::watch::Sender<bool>>,
    rx: tokio::sync::watch::Receiver<bool>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// Creates an uncancelled [`CancelToken`].
    #[must_use]
    pub fn new() -> Self {
        let (tx, rx) = tokio::sync::watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    /// Signals cancellation to all clones and awaiting tasks.
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// Returns `true` if cancellation has been signalled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// Completes once cancellation has been signalled.
    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }
}

impl From<BudgetError> for GatewayError {
    fn from(err: BudgetError) -> Self {
        Self::Budget(err.to_string())
    }
}

/// Provider authentication credential with redacted `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub enum ProviderAuth {
    None,
    Bearer(String),
}

impl fmt::Debug for ProviderAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Bearer(_) => f.debug_tuple("Bearer").field(&"[REDACTED]").finish(),
        }
    }
}

/// Explicit gateway endpoint configuration without hardcoded local defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    pub provider_id: String,
    pub endpoint_url: String,
    pub default_model: String,
    pub auth: ProviderAuth,
    pub timeout_ms: u64,
    pub expected_provenance: UsageProvenance,
}

impl GatewayConfig {
    /// Validates configuration invariants and returns the parsed `http`/`https` base URL.
    pub fn validate(&self) -> Result<Url, GatewayError> {
        if self.provider_id.trim().is_empty() {
            return Err(GatewayError::InvalidConfig(
                "provider_id must not be empty".to_string(),
            ));
        }
        if self.endpoint_url.trim().is_empty() {
            return Err(GatewayError::InvalidConfig(
                "endpoint_url must not be empty".to_string(),
            ));
        }
        if self.default_model.trim().is_empty() {
            return Err(GatewayError::InvalidConfig(
                "default_model must not be empty".to_string(),
            ));
        }
        if self.timeout_ms == 0 {
            return Err(GatewayError::InvalidConfig(
                "timeout_ms must be greater than zero".to_string(),
            ));
        }

        let parsed = Url::parse(self.endpoint_url.trim())
            .map_err(|err| GatewayError::InvalidConfig(format!("invalid endpoint_url: {err}")))?;
        match parsed.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(GatewayError::InvalidConfig(format!(
                    "unsupported URL scheme '{scheme}'; only http and https are allowed"
                )));
            }
        }
        if parsed.host_str().is_none() {
            return Err(GatewayError::InvalidConfig(
                "endpoint_url must include a host".to_string(),
            ));
        }
        Ok(parsed)
    }
}

/// Decoded Server-Sent Event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental, byte-chunk-safe Server-Sent Events (SSE) decoder.
///
/// Buffers raw bytes until `\n` delimiters so multi-byte UTF-8 sequences and
/// `\r\n` / `\n` line endings split across arbitrary chunk boundaries decode safely.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    current_event: Option<String>,
    data_lines: Vec<String>,
}

impl SseDecoder {
    /// Creates an empty incremental [`SseDecoder`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds an arbitrary byte slice and returns any completed SSE frames.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, GatewayError> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;

        while let Some(rel_nl) = self.buffer[start..].iter().position(|b| *b == b'\n') {
            let nl_idx = start + rel_nl;
            let raw_line = &self.buffer[start..nl_idx];
            let line_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let line = std::str::from_utf8(line_bytes)
                .map_err(|err| GatewayError::Decode(format!("invalid UTF-8 in SSE line: {err}")))?;
            if let Some(ev) = process_sse_line(&mut self.current_event, &mut self.data_lines, line)
            {
                events.push(ev);
            }
            start = nl_idx + 1;
        }

        if start > 0 {
            self.buffer.drain(..start);
        }
        Ok(events)
    }

    /// Flushes any trailing line and pending SSE frame at end-of-stream.
    pub fn finish(&mut self) -> Result<Option<SseEvent>, GatewayError> {
        let mut flushed = None;
        if !self.buffer.is_empty() {
            let remaining = std::mem::take(&mut self.buffer);
            let line_bytes = remaining.strip_suffix(b"\r").unwrap_or(&remaining);
            let line = std::str::from_utf8(line_bytes).map_err(|err| {
                GatewayError::Decode(format!("incomplete or invalid trailing UTF-8: {err}"))
            })?;
            flushed = process_sse_line(&mut self.current_event, &mut self.data_lines, line);
        }
        if flushed.is_some() {
            return Ok(flushed);
        }
        Ok(take_pending_event(
            &mut self.current_event,
            &mut self.data_lines,
        ))
    }
}

fn process_sse_line(
    current_event: &mut Option<String>,
    data_lines: &mut Vec<String>,
    line: &str,
) -> Option<SseEvent> {
    if line.is_empty() {
        return take_pending_event(current_event, data_lines);
    }
    if line.starts_with(':') {
        return None;
    }

    let (field, value) = match line.split_once(':') {
        Some((k, v)) => (k, v.strip_prefix(' ').unwrap_or(v)),
        None => (line, ""),
    };

    match field {
        "event" => *current_event = Some(value.to_string()),
        "data" => data_lines.push(value.to_string()),
        _ => {}
    }
    None
}

fn take_pending_event(
    current_event: &mut Option<String>,
    data_lines: &mut Vec<String>,
) -> Option<SseEvent> {
    let event = current_event.take();
    if data_lines.is_empty() {
        return None;
    }
    let data = std::mem::take(data_lines).join("\n");
    Some(SseEvent { event, data })
}

/// Builds a pure-Rust `rustls` client configuration backed by `ring` and `webpki-root-certs`.
pub fn build_rustls_client_config() -> Result<ClientConfig, GatewayError> {
    let mut roots = RootCertStore::empty();
    let (added, _ignored) =
        roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    if added == 0 {
        return Err(GatewayError::Tls(
            "failed to load any root certificates from webpki-root-certs".to_string(),
        ));
    }

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| GatewayError::Tls(format!("TLS protocol version config failed: {err}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(config)
}
