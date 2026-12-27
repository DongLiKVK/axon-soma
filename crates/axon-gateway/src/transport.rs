use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

use crate::hardening::unavailable_receipt;
use crate::{
    CancelToken, DEFAULT_MAX_SSE_FRAME_BYTES, GatewayConfig, GatewayError, ProviderAuth,
    SseDecoder, SseEvent, build_rustls_client_config,
};

const PROTOCOL_VERSION_HEADER: &str = "x-axon-protocol-version";

/// Result of a single non-retried gateway connectivity and authentication probe.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConnectivityProbeResult {
    pub ok: bool,
    pub reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_endpoint: Option<String>,
    pub message: String,
}

const MAX_PROBE_BODY_BYTES: usize = 512 * 1024;
const MAX_PROBE_MODELS: usize = 300;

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
    /// server-supplied `Retry-After` duration capped at `max_backoff_ms`.
    #[must_use]
    pub fn backoff_delay(
        &self,
        attempt: usize,
        seed: u64,
        retry_after: Option<Duration>,
    ) -> Duration {
        let cap = Duration::from_millis(self.max_backoff_ms);
        if let Some(ra) = retry_after {
            return ra.min(cap);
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
        Duration::from_millis(exp.saturating_add(jitter)).min(cap)
    }
}

/// Parses a `Retry-After` header value (delay-seconds or RFC 9110 HTTP-date) into a
/// [`Duration`] relative to [`SystemTime::now`].
#[must_use]
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    parse_retry_after_at(value, SystemTime::now())
}

/// Parses a `Retry-After` header value (delay-seconds or RFC 9110 HTTP-date) into a
/// [`Duration`] relative to the supplied `now` timestamp.
#[must_use]
pub fn parse_retry_after_at(value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<u64>().ok().map(Duration::from_secs);
    }
    let target = parse_http_date(trimmed)?;
    Some(target.duration_since(now).unwrap_or(Duration::ZERO))
}

fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let parts: Vec<&str> = raw.split_ascii_whitespace().collect();
    let (year, month, day, hms) = match parts.as_slice() {
        // IMF-fixdate: Sun, 06 Nov 1994 08:49:37 GMT
        [dow, day_s, mon_s, year_s, hms_s, "GMT"] => {
            let dow_name = dow.strip_suffix(',')?;
            if !is_short_weekday(dow_name) {
                return None;
            }
            let day = parse_ascii_u32(day_s)?;
            let month = parse_month(mon_s)?;
            if year_s.len() != 4 {
                return None;
            }
            let year = parse_ascii_u32(year_s)? as i64;
            (year, month, day, *hms_s)
        }
        // RFC 850: Sunday, 06-Nov-94 08:49:37 GMT
        [dow, dmy_s, hms_s, "GMT"] => {
            let dow_name = dow.strip_suffix(',')?;
            if !is_long_weekday(dow_name) {
                return None;
            }
            let mut dmy = dmy_s.split('-');
            let (Some(day_s), Some(mon_s), Some(yy_s), None) =
                (dmy.next(), dmy.next(), dmy.next(), dmy.next())
            else {
                return None;
            };
            let day = parse_ascii_u32(day_s)?;
            let month = parse_month(mon_s)?;
            if yy_s.len() != 2 {
                return None;
            }
            let yy = parse_ascii_u32(yy_s)? as i64;
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            (year, month, day, *hms_s)
        }
        // ANSI C asctime(): Sun Nov  6 08:49:37 1994
        [dow, mon_s, day_s, hms_s, year_s] => {
            if !is_short_weekday(dow) {
                return None;
            }
            let month = parse_month(mon_s)?;
            let day = parse_ascii_u32(day_s)?;
            if year_s.len() != 4 {
                return None;
            }
            let year = parse_ascii_u32(year_s)? as i64;
            (year, month, day, *hms_s)
        }
        _ => return None,
    };

    if year < 1970 {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if day == 0 || day > max_day {
        return None;
    }
    let (hour, min, sec) = parse_hms(hms)?;
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3_600)?
        .checked_add(u64::from(min) * 60)?
        .checked_add(u64::from(sec))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn is_short_weekday(s: &str) -> bool {
    matches!(s, "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun")
}

fn is_long_weekday(s: &str) -> bool {
    matches!(
        s,
        "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday" | "Sunday"
    )
}

fn parse_month(s: &str) -> Option<u32> {
    match s {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn parse_ascii_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split(':');
    let (Some(h_s), Some(m_s), Some(s_s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if h_s.len() != 2 || m_s.len() != 2 || s_s.len() != 2 {
        return None;
    }
    let hour = parse_ascii_u32(h_s)?;
    let min = parse_ascii_u32(m_s)?;
    let sec = parse_ascii_u32(s_s)?;
    if hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    Some((hour, min, sec.min(59)))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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
    if !is_retryable_status(resp.status()) {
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

/// Abort-on-drop guard for the spawned hyper HTTP/1.1 connection driver task.
#[derive(Debug)]
pub(crate) struct ConnectionGuard {
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl ConnectionGuard {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self {
            handle: Some(handle),
        }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// HTTP response paired with its owning connection driver guard so cancellation
/// or early return closes the underlying TCP/TLS socket immediately.
#[derive(Debug)]
pub(crate) struct ActiveResponse {
    pub(crate) response: Response<Incoming>,
    conn_guard: ConnectionGuard,
}

impl ActiveResponse {
    pub(crate) fn into_parts(self) -> (Response<Incoming>, ConnectionGuard) {
        (self.response, self.conn_guard)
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
    pub(crate) max_sse_frame_bytes: usize,
    pub(crate) prompt_cache_key_enabled: bool,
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
            max_sse_frame_bytes: DEFAULT_MAX_SSE_FRAME_BYTES,
            prompt_cache_key_enabled: true,
        })
    }

    /// Enables or disables deterministic `prompt_cache_key` derivation on OpenAI Chat and
    /// Responses requests.
    #[must_use]
    pub fn with_prompt_cache_key_enabled(mut self, enabled: bool) -> Self {
        self.prompt_cache_key_enabled = enabled;
        self
    }

    /// Returns `true` when deterministic `prompt_cache_key` emission is enabled.
    #[must_use]
    pub const fn prompt_cache_key_enabled(&self) -> bool {
        self.prompt_cache_key_enabled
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

    /// Configures the maximum byte length allowed for a single SSE line or frame payload.
    #[must_use]
    pub fn with_max_sse_frame_bytes(mut self, max_bytes: usize) -> Self {
        self.max_sse_frame_bytes = max_bytes.max(1);
        self
    }

    /// Returns the active maximum SSE line/frame byte limit.
    #[must_use]
    pub const fn max_sse_frame_bytes(&self) -> usize {
        self.max_sse_frame_bytes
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

        let (resp, _conn_guard) = self.execute_http_guarded(http_req).await?.into_parts();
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

        let (resp, _conn_guard) = self.execute_http_guarded(http_req).await?.into_parts();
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
        let mut decoder = SseDecoder::with_max_frame_bytes(self.max_sse_frame_bytes);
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

        let (resp, _conn_guard) = self.execute_http_guarded(http_req).await?.into_parts();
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
        let mut decoder = SseDecoder::with_max_frame_bytes(self.max_sse_frame_bytes);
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

        let usage = usage.unwrap_or_else(unavailable_receipt);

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

        let (resp, _conn_guard) = self.execute_http_guarded(http_req).await?.into_parts();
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

    /// Performs a single non-retried HTTP/HTTPS connectivity and auth probe against the
    /// provider's `/models` endpoint without exposing any raw credentials in the returned message.
    pub async fn probe_connectivity(&self, api_format: &str) -> ConnectivityProbeResult {
        let started = Instant::now();
        let format_norm = api_format.trim().to_ascii_lowercase();
        let base_path = self.base_url.path().trim_end_matches('/');

        let suffix = match format_norm.as_str() {
            "anthropic_messages" => {
                if base_path.ends_with("/v1") {
                    "/models"
                } else {
                    "/v1/models"
                }
            }
            "gemini_native" => {
                if base_path.ends_with("/v1beta") {
                    "/models"
                } else {
                    "/v1beta/models"
                }
            }
            _ => {
                if base_path.ends_with("/v1") || base_path.ends_with("/openai") {
                    "/models"
                } else {
                    "/v1/models"
                }
            }
        };

        let url = match self.endpoint_url(suffix, None) {
            Ok(u) => u,
            Err(err) => {
                return ConnectivityProbeResult {
                    ok: false,
                    reachable: false,
                    status: None,
                    latency_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                    model_count: None,
                    models: Vec::new(),
                    suggested_endpoint: None,
                    message: format!("端点 URL 无效：{err}"),
                };
            }
        };

        let path_and_query = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let host_header = match format_host_header(&url) {
            Ok(h) => h,
            Err(err) => {
                return ConnectivityProbeResult {
                    ok: false,
                    reachable: false,
                    status: None,
                    latency_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                    model_count: None,
                    models: Vec::new(),
                    suggested_endpoint: None,
                    message: format!("端点主机名无效：{err}"),
                };
            }
        };

        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(path_and_query)
            .header(HOST, host_header)
            .header(ACCEPT, "application/json");

        if let ProviderAuth::Bearer(token) = &self.config.auth {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                let auth_res = match format_norm.as_str() {
                    "anthropic_messages" => HeaderValue::from_str(trimmed)
                        .map(|val| (HeaderName::from_static("x-api-key"), val)),
                    "gemini_native" => HeaderValue::from_str(trimmed)
                        .map(|val| (HeaderName::from_static("x-goog-api-key"), val)),
                    _ => HeaderValue::from_str(&format!("Bearer {trimmed}"))
                        .map(|val| (AUTHORIZATION, val)),
                };
                match auth_res {
                    Ok((hdr, val)) => {
                        builder = builder.header(hdr, val);
                    }
                    Err(_) => {
                        return ConnectivityProbeResult {
                            ok: false,
                            reachable: false,
                            status: None,
                            latency_ms: started.elapsed().as_millis().min(u128::from(u64::MAX))
                                as u64,
                            model_count: None,
                            models: Vec::new(),
                            suggested_endpoint: None,
                            message: "API Key 含有非法 HTTP 头字符，请检查后重试".to_string(),
                        };
                    }
                }
            }
        }

        if format_norm == "anthropic_messages" {
            builder = builder.header(
                HeaderName::from_static("anthropic-version"),
                HeaderValue::from_static("2023-06-01"),
            );
        }

        let http_req = match builder.body(Full::new(Bytes::new())) {
            Ok(req) => req,
            Err(err) => {
                return ConnectivityProbeResult {
                    ok: false,
                    reachable: false,
                    status: None,
                    latency_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                    model_count: None,
                    models: Vec::new(),
                    suggested_endpoint: None,
                    message: format!("构造探测请求失败：{err}"),
                };
            }
        };

        let (resp, _conn_guard) = match self.execute_http_guarded(http_req).await {
            Ok(active) => active.into_parts(),
            Err(err) => {
                let mut msg = err.to_string();
                if let ProviderAuth::Bearer(token) = &self.config.auth {
                    let trimmed = token.trim();
                    if !trimmed.is_empty() {
                        msg = msg.replace(trimmed, "[REDACTED]");
                    }
                }
                return ConnectivityProbeResult {
                    ok: false,
                    reachable: false,
                    status: None,
                    latency_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                    model_count: None,
                    models: Vec::new(),
                    suggested_endpoint: None,
                    message: format!("无法连接到端点：{msg}"),
                };
            }
        };

        let status = resp.status();
        let code = status.as_u16();
        let bytes = self
            .collect_body_cancellable(resp.into_body(), None, MAX_PROBE_BODY_BYTES)
            .await
            .unwrap_or_default();
        let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        if status.is_success() {
            let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
            let models = parsed.as_ref().map(extract_model_ids).unwrap_or_default();
            let raw_array_len = parsed.as_ref().and_then(|val| {
                val.get("data")
                    .or_else(|| val.get("models"))
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::len)
            });
            let model_count = if !models.is_empty() {
                Some(raw_array_len.unwrap_or(models.len()).max(models.len()))
            } else {
                raw_array_len
            };
            let message = match model_count {
                Some(n) => format!("连接成功（发现 {n} 个可用模型，{latency_ms}ms）"),
                None => format!("连接成功（{latency_ms}ms）"),
            };
            ConnectivityProbeResult {
                ok: true,
                reachable: true,
                status: Some(code),
                latency_ms,
                model_count,
                models,
                suggested_endpoint: None,
                message,
            }
        } else if matches!(code, 401 | 403) {
            ConnectivityProbeResult {
                ok: false,
                reachable: true,
                status: Some(code),
                latency_ms,
                model_count: None,
                models: Vec::new(),
                suggested_endpoint: None,
                message: format!("端点可达，但鉴权失败（HTTP {code}），请检查 API Key"),
            }
        } else if matches!(code, 404 | 405) {
            let suggested_endpoint = suggest_v1_endpoint(&self.base_url, &format_norm);
            let message = if suggested_endpoint.is_some() {
                format!(
                    "端点可达（HTTP {code}），该网关可能未开放 /models 接口（端点可能缺少 /v1，可尝试补全）"
                )
            } else {
                format!(
                    "端点可达（HTTP {code}），该网关可能未开放 /models 接口，可直接保存后发消息验证"
                )
            };
            ConnectivityProbeResult {
                ok: false,
                reachable: true,
                status: Some(code),
                latency_ms,
                model_count: None,
                models: Vec::new(),
                suggested_endpoint,
                message,
            }
        } else {
            ConnectivityProbeResult {
                ok: false,
                reachable: true,
                status: Some(code),
                latency_ms,
                model_count: None,
                models: Vec::new(),
                suggested_endpoint: None,
                message: format!("端点返回 HTTP {code}"),
            }
        }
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

    pub(crate) async fn execute_http_guarded(
        &self,
        request: Request<Full<Bytes>>,
    ) -> Result<ActiveResponse, GatewayError> {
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
    ) -> Result<ActiveResponse, GatewayError> {
        match cancel {
            Some(c) => {
                tokio::select! {
                    biased;
                    () = c.cancelled() => Err(GatewayError::Cancelled),
                    res = self.execute_http_guarded(request) => res,
                }
            }
            None => self.execute_http_guarded(request).await,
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

    pub(crate) async fn collect_body_cancellable(
        &self,
        mut body: Incoming,
        cancel: Option<&CancelToken>,
        max_bytes: usize,
    ) -> Result<Bytes, GatewayError> {
        let deadline = Duration::from_millis(self.config.timeout_ms);
        let mut out = Vec::new();
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GatewayError::Cancelled);
            }
            let next_frame = match cancel {
                Some(c) => {
                    tokio::select! {
                        biased;
                        () = c.cancelled() => return Err(GatewayError::Cancelled),
                        res = timeout(deadline, body.frame()) => res,
                    }
                }
                None => timeout(deadline, body.frame()).await,
            };
            let frame = match next_frame {
                Ok(Some(Ok(frame))) => frame,
                Ok(Some(Err(err))) => {
                    return Err(GatewayError::Transport(format!(
                        "failed reading HTTP response body: {err}"
                    )));
                }
                Ok(None) => break,
                Err(_) => {
                    return Err(GatewayError::Transport(
                        "timed out reading HTTP response body".into(),
                    ));
                }
            };
            if let Ok(data) = frame.into_data() {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining == 0 {
                    break;
                }
                let take = data.len().min(remaining);
                out.extend_from_slice(&data[..take]);
                if out.len() >= max_bytes {
                    break;
                }
            }
        }
        Ok(Bytes::from(out))
    }
}

async fn send_http1<S>(
    stream: S,
    request: Request<Full<Bytes>>,
) -> Result<ActiveResponse, GatewayError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|err| GatewayError::Transport(format!("HTTP/1.1 handshake failed: {err}")))?;
    let conn_guard = ConnectionGuard::new(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let response = sender
        .send_request(request)
        .await
        .map_err(|err| GatewayError::Transport(format!("HTTP/1.1 request failed: {err}")))?;
    Ok(ActiveResponse {
        response,
        conn_guard,
    })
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

fn extract_model_ids(val: &serde_json::Value) -> Vec<String> {
    let Some(arr) = val
        .get("data")
        .or_else(|| val.get("models"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for item in arr {
        let raw = item
            .get("id")
            .or_else(|| item.get("name"))
            .and_then(serde_json::Value::as_str);
        let Some(raw) = raw else {
            continue;
        };
        let cleaned = raw
            .trim()
            .strip_prefix("models/")
            .unwrap_or_else(|| raw.trim());
        if cleaned.is_empty() {
            continue;
        }
        if seen.insert(cleaned.to_string()) {
            out.push(cleaned.to_string());
            if out.len() >= MAX_PROBE_MODELS {
                break;
            }
        }
    }
    out
}

fn suggest_v1_endpoint(base_url: &Url, format_norm: &str) -> Option<String> {
    if !matches!(format_norm, "openai_compat" | "openai_responses") {
        return None;
    }
    let path = base_url.path().trim_end_matches('/');
    if path.ends_with("/v1") || path.ends_with("/openai") {
        return None;
    }
    let mut suggested = base_url.clone();
    suggested.set_path(&format!("{path}/v1"));
    suggested.set_query(None);
    Some(suggested.as_str().trim_end_matches('/').to_string())
}
