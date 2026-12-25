use std::sync::Arc;
use std::time::{Duration, Instant};

use axon_budget::BudgetLedger;
use axon_observability::{TraceEventKind, TraceLevel, TraceSink};
use axon_protocol::{
    GatewayRequest, GatewayResponse, GatewayStreamEvent, GatewayStreamPayload, ProtocolVersion,
    ProviderCapabilities, ProviderUsageReceipt,
};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::{
    CancelToken, GatewayConfig, GatewayError, ProviderAuth, SseDecoder, SseEvent,
    build_rustls_client_config,
};

const PROTOCOL_VERSION_HEADER: &str = "x-axon-protocol-version";

/// Retry and exponential backoff policy for transient gateway failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: usize,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub jitter_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff_ms: 250,
            max_backoff_ms: 5_000,
            jitter_ms: 100,
        }
    }
}

impl RetryPolicy {
    /// Returns a [`RetryPolicy`] with retries disabled (`max_retries = 0`).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            max_retries: 0,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            jitter_ms: 0,
        }
    }

    /// Computes the backoff delay for retry `attempt` (0-indexed) using exponential
    /// backoff capped at `max_backoff_ms` plus deterministic jitter, honoring any
    /// server-supplied `Retry-After` duration when present.
    #[must_use]
    pub fn backoff_delay(
        &self,
        attempt: usize,
        seed: u64,
        retry_after: Option<Duration>,
    ) -> Duration {
        if let Some(ra) = retry_after {
            return ra;
        }
        let shift = (attempt as u32).min(30);
        let exp = self
            .initial_backoff_ms
            .saturating_mul(1u64 << shift)
            .min(self.max_backoff_ms);
        let jitter = if self.jitter_ms == 0 {
            0
        } else {
            let mut x = seed.wrapping_add((attempt as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^= x >> 31;
            x % self.jitter_ms.saturating_add(1)
        };
        Duration::from_millis(exp.saturating_add(jitter))
    }
}

/// Parses a numeric `Retry-After` header value (in seconds) into a [`Duration`].
#[must_use]
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok().map(Duration::from_secs)
}

pub(crate) fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

pub(crate) fn is_retryable_error(err: &GatewayError) -> bool {
    match err {
        GatewayError::HttpStatus { status, .. } => matches!(*status, 429 | 502 | 503 | 504),
        GatewayError::Transport(_) => true,
        GatewayError::InvalidConfig(_)
        | GatewayError::Protocol(_)
        | GatewayError::Budget(_)
        | GatewayError::Observability(_)
        | GatewayError::Tls(_)
        | GatewayError::Decode(_)
        | GatewayError::Cancelled => false,
    }
}

pub(crate) fn extract_retry_after(resp: &Response<Incoming>) -> Option<Duration> {
    if !matches!(resp.status().as_u16(), 429 | 503) {
        return None;
    }
    let raw = resp
        .headers()
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    parse_retry_after(raw)
}

pub(crate) async fn sleep_with_cancel(
    delay: Duration,
    cancel: Option<&CancelToken>,
) -> Result<(), GatewayError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(GatewayError::Cancelled);
    }
    if delay.is_zero() {
        return Ok(());
    }
    match cancel {
        Some(c) => {
            tokio::select! {
                biased;
                () = c.cancelled() => Err(GatewayError::Cancelled),
                () = tokio::time::sleep(delay) => Ok(()),
            }
        }
        None => {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }
}

/// Pure-Rust HTTP/1.1 + `rustls` client for versioned gateway requests, SSE streams,
/// and 6-probe capability discovery.
#[derive(Debug, Clone)]
pub struct GatewayClient {
    pub(crate) config: GatewayConfig,
    pub(crate) base_url: Url,
    tls_config: Arc<ClientConfig>,
    pub(crate) retry_policy: RetryPolicy,
}

impl GatewayClient {
    /// Validates `config` and initializes the `rustls` client configuration.
    pub fn new(config: GatewayConfig) -> Result<Self, GatewayError> {
        let base_url = config.validate()?;
        let tls_config = Arc::new(build_rustls_client_config()?);
        Ok(Self {
            config,
            base_url,
            tls_config,
            retry_policy: RetryPolicy::default(),
        })
    }

    /// Configures a custom [`RetryPolicy`] for transient failures.
    #[must_use]
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Returns the active [`RetryPolicy`].
    #[must_use]
    pub fn retry_policy(&self) -> &RetryPolicy {
        &self.retry_policy
    }

    /// Returns the validated [`GatewayConfig`].
    #[must_use]
    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    /// Sends a unary completion request (`POST <base>/v1/completions`) with pre-I/O
    /// tool validation, protocol version negotiation, and usage provenance verification.
    #[deprecated(
        note = "frozen: AxonProtocol wire format and remote 6-probe negotiation are frozen; prefer OpenAI/Anthropic standard protocols"
    )]
    pub async fn send_request(
        &self,
        req: &GatewayRequest,
    ) -> Result<GatewayResponse, GatewayError> {
        req.plan.validate_tools()?;

        let body = serde_json::to_vec(req)
            .map_err(|err| GatewayError::Decode(format!("failed to serialize request: {err}")))?;
        let url = self.endpoint_url("/v1/completions", None)?;
        let http_req = self.build_http_request(
            Method::POST,
            &url,
            req.protocol_version,
            Some("application/json"),
            None,
            Bytes::from(body),
        )?;

        let resp = self.execute_http(http_req).await?;
        let status = resp.status();
        let header_version = parse_version_header(&resp)?;
        let bytes = self.collect_body(resp.into_body()).await?;

        if !status.is_success() {
            return Err(http_status_error(status, &bytes));
        }
        if let Some(server_ver) = header_version {
            ProtocolVersion::negotiate(req.protocol_version, server_ver)?;
        }

        let decoded: GatewayResponse = serde_json::from_slice(&bytes).map_err(|err| {
            GatewayError::Decode(format!("failed to decode GatewayResponse: {err}"))
        })?;
        ProtocolVersion::negotiate(req.protocol_version, decoded.protocol_version)?;

        if decoded.usage.provenance != self.config.expected_provenance {
            return Err(GatewayError::Decode(format!(
                "usage provenance mismatch: expected {:?}, got {:?}",
                self.config.expected_provenance, decoded.usage.provenance
            )));
        }

        Ok(decoded)
    }

    /// Executes [`Self::send_request`] while recording latency and usage provenance into
    /// optional [`BudgetLedger`] and [`TraceSink`] observers.
    #[deprecated(
        note = "frozen: AxonProtocol wire format and remote 6-probe negotiation are frozen; prefer OpenAI/Anthropic standard protocols"
    )]
    #[allow(deprecated)]
    pub async fn send_request_tracked(
        &self,
        req: &GatewayRequest,
        budget: Option<&mut BudgetLedger>,
        mut sink: Option<&mut dyn TraceSink>,
        timestamp_ms: u64,
    ) -> Result<GatewayResponse, GatewayError> {
        let started = Instant::now();
        let result = self.send_request(req).await;
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        if let Some(trace) = sink.as_deref_mut() {
            let (level, detail) = match &result {
                Ok(_) => (TraceLevel::Info, None),
                Err(err) => (TraceLevel::Error, Some(err.to_string())),
            };
            trace.emit(
                level,
                timestamp_ms,
                TraceEventKind::LatencyMeasured {
                    operation: "gateway.send_request".to_string(),
                    duration_ms,
                    ok: result.is_ok(),
                    detail,
                },
            )?;
        }

        if let Ok(resp) = &result {
            if let Some(ledger) = budget {
                ledger.record_receipt(&resp.usage, None)?;
            }
            if let Some(trace) = sink {
                trace.emit(
                    TraceLevel::Info,
                    timestamp_ms,
                    TraceEventKind::UsageObserved {
                        provider_id: self.config.provider_id.clone(),
                        model_id: resp.model.clone(),
                        request_id: resp.request_id,
                        receipt: resp.usage.clone(),
                    },
                )?;
            }
        }

        result
    }

    /// Sends a streaming request (`POST <base>/v1/stream`) and incrementally decodes
    /// SSE frames into negotiated [`GatewayStreamEvent`] records.
    #[deprecated(
        note = "frozen: AxonProtocol wire format and remote 6-probe negotiation are frozen; prefer OpenAI/Anthropic standard protocols"
    )]
    pub async fn send_stream(
        &self,
        req: &GatewayRequest,
    ) -> Result<Vec<GatewayStreamEvent>, GatewayError> {
        req.plan.validate_tools()?;

        let body = serde_json::to_vec(req)
            .map_err(|err| GatewayError::Decode(format!("failed to serialize request: {err}")))?;
        let url = self.endpoint_url("/v1/stream", None)?;
        let http_req = self.build_http_request(
            Method::POST,
            &url,
            req.protocol_version,
            Some("application/json"),
            Some("text/event-stream"),
            Bytes::from(body),
        )?;

        let resp = self.execute_http(http_req).await?;
        let status = resp.status();
        let header_version = parse_version_header(&resp)?;
        if !status.is_success() {
            let bytes = self.collect_body(resp.into_body()).await?;
            return Err(http_status_error(status, &bytes));
        }
        if let Some(server_ver) = header_version {
            ProtocolVersion::negotiate(req.protocol_version, server_ver)?;
        }

        let mut body_stream = resp.into_body();
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        let deadline = Duration::from_millis(self.config.timeout_ms);

        while let Some(frame_res) = timeout(deadline, body_stream.frame())
            .await
            .map_err(|_| GatewayError::Transport("timed out reading SSE stream frame".into()))?
        {
            let frame = frame_res
                .map_err(|err| GatewayError::Transport(format!("SSE body read error: {err}")))?;
            if let Ok(data) = frame.into_data() {
                for sse in decoder.feed(&data)? {
                    push_stream_event(&mut events, sse, req.protocol_version)?;
                }
            }
        }
        if let Some(sse) = decoder.finish()? {
            push_stream_event(&mut events, sse, req.protocol_version)?;
        }

        Ok(events)
    }

    /// Sends a streaming request (`POST <base>/v1/stream`), invokes `on_delta` for each
    /// [`GatewayStreamPayload::TextDelta`], enforces usage provenance, and returns a unified
    /// [`GatewayResponse`].
    #[deprecated(
        note = "frozen: AxonProtocol wire format and remote 6-probe negotiation are frozen; prefer OpenAI/Anthropic standard protocols"
    )]
    pub async fn send_stream_with_callback<F>(
        &self,
        req: &GatewayRequest,
        mut on_delta: F,
    ) -> Result<GatewayResponse, GatewayError>
    where
        F: FnMut(&str) + Send,
    {
        req.plan.validate_tools()?;

        let body = serde_json::to_vec(req)
            .map_err(|err| GatewayError::Decode(format!("failed to serialize request: {err}")))?;
        let url = self.endpoint_url("/v1/stream", None)?;
        let http_req = self.build_http_request(
            Method::POST,
            &url,
            req.protocol_version,
            Some("application/json"),
            Some("text/event-stream"),
            Bytes::from(body),
        )?;

        let resp = self.execute_http(http_req).await?;
        let status = resp.status();
        let header_version = parse_version_header(&resp)?;
        if !status.is_success() {
            let bytes = self.collect_body(resp.into_body()).await?;
            return Err(http_status_error(status, &bytes));
        }
        if let Some(server_ver) = header_version {
            ProtocolVersion::negotiate(req.protocol_version, server_ver)?;
        }

        let mut body_stream = resp.into_body();
        let mut decoder = SseDecoder::new();
        let mut output_text = String::new();
        let mut tool_calls = Vec::new();
        let mut usage: Option<ProviderUsageReceipt> = None;
        let mut finish_reason: Option<String> = None;
        let deadline = Duration::from_millis(self.config.timeout_ms);

        while let Some(frame_res) = timeout(deadline, body_stream.frame())
            .await
            .map_err(|_| GatewayError::Transport("timed out reading SSE stream frame".into()))?
        {
            let frame = frame_res
                .map_err(|err| GatewayError::Transport(format!("SSE body read error: {err}")))?;
            if let Ok(data) = frame.into_data() {
                for sse in decoder.feed(&data)? {
                    let mut batch = Vec::new();
                    push_stream_event(&mut batch, sse, req.protocol_version)?;
                    for ev in batch {
                        apply_axon_stream_event(
                            ev,
                            self.config.expected_provenance,
                            &mut output_text,
                            &mut tool_calls,
                            &mut usage,
                            &mut finish_reason,
                            &mut on_delta,
                        )?;
                    }
                }
            }
        }
        if let Some(sse) = decoder.finish()? {
            let mut batch = Vec::new();
            push_stream_event(&mut batch, sse, req.protocol_version)?;
            for ev in batch {
                apply_axon_stream_event(
                    ev,
                    self.config.expected_provenance,
                    &mut output_text,
                    &mut tool_calls,
                    &mut usage,
                    &mut finish_reason,
                    &mut on_delta,
                )?;
            }
        }

        let usage = usage.unwrap_or(ProviderUsageReceipt {
            total_input_tokens: None,
            cached_input_tokens: None,
            uncached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: None,
            provenance: self.config.expected_provenance,
            raw_source: Some(format!("axon_stream:{}", self.config.provider_id)),
        });

        Ok(GatewayResponse {
            protocol_version: req.protocol_version,
            request_id: req.request_id,
            model: req.model.clone(),
            output_text,
            reasoning_content: None,
            tool_calls,
            usage,
            finish_reason,
        })
    }

    /// Queries the 6-probe capability matrix (`GET <base>/v1/capabilities?model=<model>`),
    /// preserving `None` (unknown) vs `Some(false)` (unsupported) and `probe_evidence`.
    #[deprecated(
        note = "frozen: AxonProtocol wire format and remote 6-probe negotiation are frozen; prefer OpenAI/Anthropic standard protocols"
    )]
    pub async fn probe_capabilities(
        &self,
        model: &str,
    ) -> Result<ProviderCapabilities, GatewayError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(GatewayError::InvalidConfig(
                "model must not be empty for capability probe".to_string(),
            ));
        }

        let url = self.endpoint_url("/v1/capabilities", Some(("model", model)))?;
        let http_req = self.build_http_request(
            Method::GET,
            &url,
            ProtocolVersion::CURRENT,
            None,
            Some("application/json"),
            Bytes::new(),
        )?;

        let resp = self.execute_http(http_req).await?;
        let status = resp.status();
        let header_version = parse_version_header(&resp)?;
        let bytes = self.collect_body(resp.into_body()).await?;

        if !status.is_success() {
            return Err(http_status_error(status, &bytes));
        }
        if let Some(server_ver) = header_version {
            ProtocolVersion::negotiate(ProtocolVersion::CURRENT, server_ver)?;
        }

        serde_json::from_slice(&bytes).map_err(|err| {
            GatewayError::Decode(format!("failed to decode ProviderCapabilities: {err}"))
        })
    }

    pub(crate) fn endpoint_url(
        &self,
        suffix: &str,
        query: Option<(&str, &str)>,
    ) -> Result<Url, GatewayError> {
        let mut url = self.base_url.clone();
        let base_path = url.path().trim_end_matches('/');
        let joined = format!("{base_path}{suffix}");
        url.set_path(&joined);
        url.set_query(None);
        if let Some((k, v)) = query {
            url.query_pairs_mut().append_pair(k, v);
        }
        Ok(url)
    }

    pub(crate) fn build_http_request(
        &self,
        method: Method,
        url: &Url,
        protocol_version: ProtocolVersion,
        content_type: Option<&str>,
        accept: Option<&str>,
        body: Bytes,
    ) -> Result<Request<Full<Bytes>>, GatewayError> {
        let path_and_query = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let host_header = format_host_header(url)?;

        let mut builder = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(HOST, host_header)
            .header(
                HeaderName::from_static(PROTOCOL_VERSION_HEADER),
                HeaderValue::from_str(&protocol_version.to_string()).map_err(|err| {
                    GatewayError::InvalidConfig(format!("invalid version header: {err}"))
                })?,
            );

        if let Some(ct) = content_type {
            builder = builder.header(CONTENT_TYPE, ct);
        }
        if let Some(acc) = accept {
            builder = builder.header(ACCEPT, acc);
        }
        if let ProviderAuth::Bearer(token) = &self.config.auth {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                let value = HeaderValue::from_str(&format!("Bearer {trimmed}")).map_err(|err| {
                    GatewayError::InvalidConfig(format!("invalid authorization header: {err}"))
                })?;
                builder = builder.header(AUTHORIZATION, value);
            }
        }

        builder
            .body(Full::new(body))
            .map_err(|err| GatewayError::Transport(format!("failed to build HTTP request: {err}")))
    }

    pub(crate) async fn execute_http(
        &self,
        request: Request<Full<Bytes>>,
    ) -> Result<Response<Incoming>, GatewayError> {
        let host = self
            .base_url
            .host_str()
            .ok_or_else(|| GatewayError::InvalidConfig("missing host".to_string()))?
            .to_string();
        let port = self
            .base_url
            .port_or_known_default()
            .ok_or_else(|| GatewayError::InvalidConfig("missing port".to_string()))?;
        let is_https = self.base_url.scheme() == "https";
        let deadline = Duration::from_millis(self.config.timeout_ms);

        timeout(deadline, async move {
            let tcp = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|err| {
                    GatewayError::Transport(format!("TCP connect to {host}:{port} failed: {err}"))
                })?;

            if is_https {
                let server_name = ServerName::try_from(host.clone()).map_err(|err| {
                    GatewayError::Tls(format!("invalid TLS server name '{host}': {err}"))
                })?;
                let connector = TlsConnector::from(Arc::clone(&self.tls_config));
                let tls_stream = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|err| GatewayError::Tls(format!("TLS handshake failed: {err}")))?;
                send_http1(tls_stream, request).await
            } else {
                send_http1(tcp, request).await
            }
        })
        .await
        .map_err(|_| {
            GatewayError::Transport(format!(
                "gateway HTTP request timed out after {}ms",
                self.config.timeout_ms
            ))
        })?
    }

    pub(crate) async fn send_http_cancellable(
        &self,
        request: Request<Full<Bytes>>,
        cancel: Option<&CancelToken>,
    ) -> Result<Response<Incoming>, GatewayError> {
        match cancel {
            Some(c) => {
                tokio::select! {
                    biased;
                    () = c.cancelled() => Err(GatewayError::Cancelled),
                    res = self.execute_http(request) => res,
                }
            }
            None => self.execute_http(request).await,
        }
    }

    pub(crate) async fn collect_body(&self, body: Incoming) -> Result<Bytes, GatewayError> {
        let deadline = Duration::from_millis(self.config.timeout_ms);
        let collected = timeout(deadline, body.collect())
            .await
            .map_err(|_| GatewayError::Transport("timed out reading HTTP response body".into()))?
            .map_err(|err| {
                GatewayError::Transport(format!("failed reading HTTP response body: {err}"))
            })?;
        Ok(collected.to_bytes())
    }
}

async fn send_http1<S>(
    stream: S,
    request: Request<Full<Bytes>>,
) -> Result<Response<Incoming>, GatewayError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|err| GatewayError::Transport(format!("HTTP/1.1 handshake failed: {err}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .send_request(request)
        .await
        .map_err(|err| GatewayError::Transport(format!("HTTP/1.1 request failed: {err}")))
}

fn format_host_header(url: &Url) -> Result<String, GatewayError> {
    let host = url
        .host_str()
        .ok_or_else(|| GatewayError::InvalidConfig("endpoint_url missing host".to_string()))?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn parse_version_header(
    resp: &Response<Incoming>,
) -> Result<Option<ProtocolVersion>, GatewayError> {
    let Some(raw) = resp.headers().get(PROTOCOL_VERSION_HEADER) else {
        return Ok(None);
    };
    let text = raw
        .to_str()
        .map_err(|err| GatewayError::Decode(format!("invalid version header encoding: {err}")))?;
    Ok(Some(ProtocolVersion::parse(text.trim())?))
}

pub(crate) fn http_status_error(status: StatusCode, body: &[u8]) -> GatewayError {
    GatewayError::HttpStatus {
        status: status.as_u16(),
        body: String::from_utf8_lossy(body).into_owned(),
    }
}

fn apply_axon_stream_event<F>(
    ev: GatewayStreamEvent,
    expected_provenance: axon_protocol::UsageProvenance,
    output_text: &mut String,
    tool_calls: &mut Vec<axon_protocol::ToolCallRequest>,
    usage_slot: &mut Option<ProviderUsageReceipt>,
    finish_reason: &mut Option<String>,
    on_delta: &mut F,
) -> Result<(), GatewayError>
where
    F: FnMut(&str),
{
    match ev.payload {
        GatewayStreamPayload::TextDelta { delta } => {
            if !delta.is_empty() {
                output_text.push_str(&delta);
                on_delta(&delta);
            }
            Ok(())
        }
        GatewayStreamPayload::ReasoningDelta { .. }
        | GatewayStreamPayload::ToolCallDelta { .. } => Ok(()),
        GatewayStreamPayload::ToolCallReady { request } => {
            tool_calls.push(request);
            Ok(())
        }
        GatewayStreamPayload::Usage { receipt } => {
            if receipt.provenance != expected_provenance {
                return Err(GatewayError::Decode(format!(
                    "usage provenance mismatch: expected {expected_provenance:?}, got {:?}",
                    receipt.provenance
                )));
            }
            *usage_slot = Some(receipt);
            Ok(())
        }
        GatewayStreamPayload::Completed {
            finish_reason: reason,
        } => {
            *finish_reason = reason;
            Ok(())
        }
        GatewayStreamPayload::Error { code, message } => Err(GatewayError::Transport(format!(
            "stream error [{code}]: {message}"
        ))),
    }
}

fn push_stream_event(
    events: &mut Vec<GatewayStreamEvent>,
    sse: SseEvent,
    client_version: ProtocolVersion,
) -> Result<(), GatewayError> {
    let trimmed = sse.data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(());
    }
    let parsed: GatewayStreamEvent = serde_json::from_str(trimmed).map_err(|err| {
        GatewayError::Decode(format!("failed to decode GatewayStreamEvent: {err}"))
    })?;
    ProtocolVersion::negotiate(client_version, parsed.protocol_version)?;
    events.push(parsed);
    Ok(())
}
