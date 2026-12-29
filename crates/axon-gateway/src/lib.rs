#![forbid(unsafe_code)]

//! L4 pure-Rust HTTP/1.1 + `rustls` gateway transport, SSE decoder, and cache probes.

mod anthropic;
pub mod controlled_egress;
mod gemini;
#[allow(dead_code)]
mod hardening;
pub mod model_limits;
mod openai;
mod proxy;
mod proxy_match;
mod router;
mod transport;
mod transport_probe;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_dirty_sse;
#[cfg(test)]
mod tests_hardening;
#[cfg(test)]
mod tests_proxy;
#[cfg(test)]
mod tests_router_cache;

pub use hardening::extract_reasoning_tokens;
pub use model_limits::{
    default_context_window_tokens_for_model, default_max_output_tokens_for_model,
    lookup_probed_context_window, record_probed_context_window, resolve_context_window_tokens,
    resolve_max_output_tokens,
};
pub use openai::{OpenAiStreamDelta, derive_prompt_cache_key};
pub use router::*;
pub use rustls;
pub use tokio_rustls;
pub use transport::*;

/// Preserves upstream `PromptPlan.active_tools` order (append-only for KV-cache prefix
/// stability) while deduplicating repeated tool names by keeping the first occurrence.
pub(crate) fn preserve_tools_append_only(
    schemas: &[axon_protocol::ToolSchema],
) -> Vec<&axon_protocol::ToolSchema> {
    let mut seen = std::collections::HashSet::with_capacity(schemas.len());
    schemas
        .iter()
        .filter(|s| seen.insert(s.name.as_str()))
        .collect()
}

/// Default upper bound (in bytes) for a single SSE line or accumulated SSE frame payload.
pub const DEFAULT_MAX_SSE_FRAME_BYTES: usize = 4 * 1024 * 1024;

use std::{fmt, sync::Arc};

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
/// `\r\n` / `\n` line endings split across arbitrary chunk boundaries decode safely,
/// while bounding individual line and accumulated frame sizes to prevent unbounded buffering.
#[derive(Debug)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    current_event: Option<String>,
    data_lines: Vec<String>,
    current_frame_bytes: usize,
    max_frame_bytes: usize,
    seen_first_line: bool,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self {
            buffer: Vec::new(),
            current_event: None,
            data_lines: Vec::new(),
            current_frame_bytes: 0,
            max_frame_bytes: DEFAULT_MAX_SSE_FRAME_BYTES,
            seen_first_line: false,
        }
    }
}

impl SseDecoder {
    /// Creates an empty incremental [`SseDecoder`] with [`DEFAULT_MAX_SSE_FRAME_BYTES`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty incremental [`SseDecoder`] with an explicit per-line / per-frame byte cap.
    #[must_use]
    pub fn with_max_frame_bytes(max_frame_bytes: usize) -> Self {
        Self {
            max_frame_bytes: max_frame_bytes.max(1),
            ..Self::default()
        }
    }

    /// Returns the configured maximum byte length for a single SSE line or frame payload.
    #[must_use]
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    fn reset_state(&mut self) {
        self.buffer.clear();
        self.current_event = None;
        self.data_lines.clear();
        self.current_frame_bytes = 0;
    }

    /// Feeds an arbitrary byte slice and returns any completed SSE frames.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, GatewayError> {
        let mut events = Vec::new();
        let mut offset = 0;

        while let Some(rel_nl) = chunk[offset..].iter().position(|b| *b == b'\n') {
            let line_end = offset + rel_nl;
            let raw_segment = &chunk[offset..line_end];

            let owned_line: Vec<u8>;
            let raw_line: &[u8] = if self.buffer.is_empty() {
                raw_segment
            } else {
                let combined_len = self.buffer.len().saturating_add(raw_segment.len());
                let max_with_cr = self.max_frame_bytes.saturating_add(1);
                if combined_len > max_with_cr {
                    let limit = self.max_frame_bytes;
                    self.reset_state();
                    return Err(GatewayError::Decode(format!(
                        "SSE line exceeds maximum allowed size of {limit} bytes"
                    )));
                }
                let mut combined = std::mem::take(&mut self.buffer);
                combined.extend_from_slice(raw_segment);
                owned_line = combined;
                &owned_line
            };

            let line_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if line_bytes.len() > self.max_frame_bytes {
                let limit = self.max_frame_bytes;
                self.reset_state();
                return Err(GatewayError::Decode(format!(
                    "SSE line exceeds maximum allowed size of {limit} bytes"
                )));
            }

            let line = match std::str::from_utf8(line_bytes) {
                Ok(s) => s,
                Err(err) => {
                    self.reset_state();
                    return Err(GatewayError::Decode(format!(
                        "invalid UTF-8 in SSE line: {err}"
                    )));
                }
            };
            let line = if !self.seen_first_line {
                self.seen_first_line = true;
                line.strip_prefix('\u{FEFF}').unwrap_or(line)
            } else {
                line
            };

            match process_sse_line(
                &mut self.current_event,
                &mut self.data_lines,
                &mut self.current_frame_bytes,
                self.max_frame_bytes,
                line,
            ) {
                Ok(Some(ev)) => events.push(ev),
                Ok(None) => {}
                Err(err) => {
                    self.reset_state();
                    return Err(err);
                }
            }
            offset = line_end + 1;
        }

        if offset < chunk.len() {
            let rem = &chunk[offset..];
            let new_len = self.buffer.len().saturating_add(rem.len());
            let allow_trailing_cr =
                rem.last() == Some(&b'\r') && new_len == self.max_frame_bytes.saturating_add(1);
            if new_len > self.max_frame_bytes && !allow_trailing_cr {
                let limit = self.max_frame_bytes;
                self.reset_state();
                return Err(GatewayError::Decode(format!(
                    "SSE line exceeds maximum allowed size of {limit} bytes"
                )));
            }
            self.buffer.extend_from_slice(rem);
        }

        Ok(events)
    }

    /// Flushes any trailing line and pending SSE frame at end-of-stream.
    pub fn finish(&mut self) -> Result<Option<SseEvent>, GatewayError> {
        let mut flushed = None;
        if !self.buffer.is_empty() {
            let remaining = std::mem::take(&mut self.buffer);
            let line_bytes = remaining.strip_suffix(b"\r").unwrap_or(&remaining);
            if line_bytes.len() > self.max_frame_bytes {
                let limit = self.max_frame_bytes;
                self.reset_state();
                return Err(GatewayError::Decode(format!(
                    "SSE line exceeds maximum allowed size of {limit} bytes"
                )));
            }
            let line = match std::str::from_utf8(line_bytes) {
                Ok(s) => s,
                Err(err) => {
                    self.reset_state();
                    return Err(GatewayError::Decode(format!(
                        "incomplete or invalid trailing UTF-8: {err}"
                    )));
                }
            };
            let line = if !self.seen_first_line {
                self.seen_first_line = true;
                line.strip_prefix('\u{FEFF}').unwrap_or(line)
            } else {
                line
            };
            flushed = match process_sse_line(
                &mut self.current_event,
                &mut self.data_lines,
                &mut self.current_frame_bytes,
                self.max_frame_bytes,
                line,
            ) {
                Ok(ev) => ev,
                Err(err) => {
                    self.reset_state();
                    return Err(err);
                }
            };
        }
        if flushed.is_some() {
            return Ok(flushed);
        }
        Ok(take_pending_event(
            &mut self.current_event,
            &mut self.data_lines,
            &mut self.current_frame_bytes,
        ))
    }
}

fn process_sse_line(
    current_event: &mut Option<String>,
    data_lines: &mut Vec<String>,
    current_frame_bytes: &mut usize,
    max_frame_bytes: usize,
    line: &str,
) -> Result<Option<SseEvent>, GatewayError> {
    if line.is_empty() {
        return Ok(take_pending_event(
            current_event,
            data_lines,
            current_frame_bytes,
        ));
    }
    if line.starts_with(':') {
        return Ok(None);
    }

    let (field, value) = match line.split_once(':') {
        Some((k, v)) => (k, v.strip_prefix(' ').unwrap_or(v)),
        None => (line, ""),
    };

    match field {
        "event" => {
            let prev_len = current_event.as_ref().map_or(0, String::len);
            let next_len = current_frame_bytes
                .saturating_sub(prev_len)
                .saturating_add(value.len());
            if next_len > max_frame_bytes {
                return Err(GatewayError::Decode(format!(
                    "SSE frame exceeds maximum allowed size of {max_frame_bytes} bytes"
                )));
            }
            *current_frame_bytes = next_len;
            *current_event = Some(value.to_string());
        }
        "data" => {
            let sep = usize::from(!data_lines.is_empty());
            let next_len = current_frame_bytes
                .saturating_add(sep)
                .saturating_add(value.len());
            if next_len > max_frame_bytes {
                return Err(GatewayError::Decode(format!(
                    "SSE frame exceeds maximum allowed size of {max_frame_bytes} bytes"
                )));
            }
            *current_frame_bytes = next_len;
            data_lines.push(value.to_string());
        }
        _ => {}
    }
    Ok(None)
}

fn take_pending_event(
    current_event: &mut Option<String>,
    data_lines: &mut Vec<String>,
    current_frame_bytes: &mut usize,
) -> Option<SseEvent> {
    *current_frame_bytes = 0;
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
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| GatewayError::Tls(format!("TLS protocol version config failed: {err}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}
