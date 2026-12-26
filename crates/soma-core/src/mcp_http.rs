//! Remote Streamable HTTP/SSE MCP client for Harness v3.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axon_gateway::rustls::ClientConfig;
use axon_gateway::rustls::pki_types::ServerName;
use axon_gateway::tokio_rustls::TlsConnector;
use axon_gateway::{GatewayError, SseDecoder, SseEvent, build_rustls_client_config};
use axon_ops_adapter::reject_legacy_ops_api;
use axon_protocol::{ToolAccessMode, ToolSchema, validate_tool_identifier};
use http::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderName, HeaderValue, RETRY_AFTER,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::{McpCallError, McpCallOutput, SOMA_CORE_VERSION, SomaError, redact_mcp_output};

const DEFAULT_MCP_HTTP_TIMEOUT_MS: u64 = 15_000;
const MIN_MCP_HTTP_TIMEOUT_MS: u64 = 100;
const MAX_MCP_HTTP_TIMEOUT_MS: u64 = 120_000;
const MAX_MCP_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";

/// Default hard cap for a single MCP SSE frame/line (256 KiB).
pub const DEFAULT_MAX_MCP_SSE_FRAME_BYTES: usize = 256 * 1024;

/// Default maximum retry count for transient HTTP 429/502/503 responses.
pub const DEFAULT_MCP_HTTP_MAX_RETRIES: u32 = 3;

/// Default initial exponential backoff delay for retryable HTTP statuses (200 ms).
pub const DEFAULT_MCP_HTTP_INITIAL_BACKOFF_MS: u64 = 200;

/// Default upper bound on exponential backoff delay (2 seconds).
pub const DEFAULT_MCP_HTTP_MAX_BACKOFF_MS: u64 = 2_000;

/// Finite exponential backoff policy for retryable HTTP statuses (`429`, `502`, `503`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpHttpRetryPolicy {
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for McpHttpRetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MCP_HTTP_MAX_RETRIES,
            initial_backoff_ms: DEFAULT_MCP_HTTP_INITIAL_BACKOFF_MS,
            max_backoff_ms: DEFAULT_MCP_HTTP_MAX_BACKOFF_MS,
        }
    }
}

/// Resilience telemetry counters observed by an [`McpHttpClient`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpHttpStats {
    pub retry_count: u64,
    pub session_rehandshakes: u64,
}

/// Configuration for a remote Streamable HTTP/SSE MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpHttpConfig {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub read_only_hint: bool,
}

#[derive(Clone)]
struct RedactedCredential(String);

impl fmt::Debug for RedactedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

enum RpcCallError {
    JsonRpc { code: i64, message: String },
    Transport(String),
    InvalidRequest(String),
}

/// Async client for a remote Streamable HTTP/SSE MCP server speaking JSON-RPC 2.0.
#[derive(Debug)]
pub struct McpHttpClient {
    config: McpHttpConfig,
    url: Url,
    tls_config: Arc<ClientConfig>,
    session_id: RwLock<Option<String>>,
    next_id: AtomicU64,
    credential: Option<RedactedCredential>,
    retry_policy: McpHttpRetryPolicy,
    max_sse_frame_bytes: usize,
    retry_count: AtomicU64,
    session_rehandshakes: AtomicU64,
}

impl McpHttpClient {
    /// Creates a new [`McpHttpClient`], resolving any configured `auth_env` via `std::env::var`.
    pub fn new(config: McpHttpConfig) -> Result<Self, SomaError> {
        Self::new_with_env_lookup(config, |key| std::env::var(key).ok())
    }

    /// Creates a new [`McpHttpClient`] using an injectable environment lookup closure.
    ///
    /// Resolved credential values are never exposed in [`Debug`] output or error messages.
    pub fn new_with_env_lookup<F>(config: McpHttpConfig, env_lookup: F) -> Result<Self, SomaError>
    where
        F: Fn(&str) -> Option<String>,
    {
        if config.name.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "MCP HTTP server name must not be empty".to_string(),
            ));
        }

        let url = Url::parse(config.url.trim()).map_err(|err| {
            SomaError::InvalidRequest(format!("invalid MCP HTTP server URL: {err}"))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(SomaError::InvalidRequest(format!(
                "unsupported MCP HTTP URL scheme '{}'; expected http or https",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(SomaError::InvalidRequest(
                "MCP HTTP URL must not contain embedded credentials".to_string(),
            ));
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(SomaError::InvalidRequest(
                "MCP HTTP URL missing host".to_string(),
            ));
        }
        if url.port_or_known_default().is_none() {
            return Err(SomaError::InvalidRequest(
                "MCP HTTP URL missing port".to_string(),
            ));
        }

        let tls_config = Arc::new(build_rustls_client_config()?);
        let credential = config
            .auth_env
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .and_then(env_lookup)
            .map(|val| val.trim().to_string())
            .filter(|val| !val.is_empty())
            .map(RedactedCredential);

        Ok(Self {
            config,
            url,
            tls_config,
            session_id: RwLock::new(None),
            next_id: AtomicU64::new(0),
            credential,
            retry_policy: McpHttpRetryPolicy::default(),
            max_sse_frame_bytes: DEFAULT_MAX_MCP_SSE_FRAME_BYTES,
            retry_count: AtomicU64::new(0),
            session_rehandshakes: AtomicU64::new(0),
        })
    }

    /// Configures a custom finite exponential backoff policy for HTTP `429`/`502`/`503` responses.
    #[must_use]
    pub fn with_retry_policy(mut self, policy: McpHttpRetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Configures a hard byte cap for individual SSE frames/lines.
    #[must_use]
    pub fn with_max_sse_frame_bytes(mut self, max_bytes: usize) -> Self {
        self.max_sse_frame_bytes = max_bytes.max(1);
        self
    }

    /// Returns retry and automatic session re-handshake counts recorded by this client.
    #[must_use]
    pub fn stats(&self) -> McpHttpStats {
        McpHttpStats {
            retry_count: self.retry_count.load(Ordering::Relaxed),
            session_rehandshakes: self.session_rehandshakes.load(Ordering::Relaxed),
        }
    }

    /// Returns outbound HTTP header pairs with sensitive auth headers masked as `[REDACTED]`.
    #[must_use]
    pub fn redacted_request_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            (
                "accept".to_string(),
                "application/json, text/event-stream".to_string(),
            ),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        if self.credential.is_some() {
            headers.push(("authorization".to_string(), "[REDACTED]".to_string()));
        }
        if let Some(sid) = self.session_id()
            && !sid.is_empty()
        {
            headers.push((MCP_SESSION_ID_HEADER.to_string(), sid));
        }
        headers
    }

    /// Returns the last `Mcp-Session-Id` captured from the server, if any.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        self.session_id.read().clone()
    }

    /// Performs the MCP `initialize` JSON-RPC handshake.
    pub async fn initialize(&self) -> Result<Value, SomaError> {
        self.rpc_call_soma(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "axon-soma",
                    "version": SOMA_CORE_VERSION,
                }
            }),
        )
        .await
    }

    /// Lists tools advertised by the remote server via `tools/list` and validates their identifiers.
    pub async fn list_tools(&self) -> Result<Vec<ToolSchema>, SomaError> {
        let result = self.rpc_call_soma("tools/list", json!({})).await?;
        let Some(arr) = result.get("tools").and_then(Value::as_array) else {
            return Err(SomaError::Io(
                "MCP tools/list response missing 'tools' array".to_string(),
            ));
        };

        let mut schemas = Vec::with_capacity(arr.len());
        for raw_tool in arr {
            let Some(raw_name) = raw_tool.get("name").and_then(Value::as_str) else {
                return Err(SomaError::Io(
                    "MCP tool entry missing string 'name'".to_string(),
                ));
            };
            if raw_name.is_empty()
                || raw_name
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(SomaError::InvalidRequest(format!(
                    "invalid MCP tool name '{raw_name}'"
                )));
            }
            validate_tool_identifier(raw_name)?;
            reject_legacy_ops_api(raw_name)
                .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;

            let annotations = raw_tool.get("annotations").unwrap_or(&Value::Null);
            let destructive = annotations
                .get("destructiveHint")
                .or_else(|| annotations.get("destructive_hint"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ro_explicit_false = annotations
                .get("readOnlyHint")
                .or_else(|| annotations.get("read_only_hint"))
                .and_then(Value::as_bool)
                == Some(false);
            let access_mode = if self.config.read_only_hint && !destructive && !ro_explicit_false {
                ToolAccessMode::ReadOnly
            } else {
                ToolAccessMode::Mutating
            };

            let description = raw_tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let input_schema = raw_tool
                .get("inputSchema")
                .or_else(|| raw_tool.get("input_schema"))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object" }));

            schemas.push(ToolSchema {
                name: raw_name.to_string(),
                description,
                access_mode,
                input_schema,
                idempotent: access_mode == ToolAccessMode::ReadOnly,
            });
        }

        Ok(schemas)
    }

    /// Invokes a remote MCP tool via `tools/call`.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<McpCallOutput, McpCallError> {
        if name.trim().is_empty() {
            return Err(McpCallError::NotFound(name.to_string()));
        }

        let started = Instant::now();
        let rpc_res = self
            .send_rpc(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await;
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        match rpc_res {
            Ok(result) => {
                let is_error = result
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let raw_text = extract_mcp_result_text(&result);
                let redacted = self.redact_sensitive(&raw_text);
                Ok(McpCallOutput {
                    ok: !is_error,
                    output_text: redacted.clone(),
                    error: is_error.then_some(redacted),
                    duration_ms,
                })
            }
            Err(RpcCallError::JsonRpc { code, message }) => {
                let redacted = self.redact_sensitive(&format!("[{code}] {message}"));
                Ok(McpCallOutput {
                    ok: false,
                    output_text: String::new(),
                    error: Some(redacted),
                    duration_ms,
                })
            }
            Err(RpcCallError::Transport(msg) | RpcCallError::InvalidRequest(msg)) => {
                Err(McpCallError::Degraded {
                    extension_id: self.config.name.clone(),
                    diagnostic: self.redact_sensitive(&msg),
                })
            }
        }
    }

    /// Lists resources advertised by the remote server via `resources/list`.
    pub async fn list_resources(&self) -> Result<Value, SomaError> {
        self.rpc_call_soma("resources/list", json!({})).await
    }

    /// Reads a resource by URI via `resources/read`.
    pub async fn read_resource(&self, uri: &str) -> Result<Value, SomaError> {
        if uri.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "MCP resource uri must not be empty".to_string(),
            ));
        }
        self.rpc_call_soma("resources/read", json!({ "uri": uri }))
            .await
    }

    /// Lists prompts advertised by the remote server via `prompts/list`.
    pub async fn list_prompts(&self) -> Result<Value, SomaError> {
        self.rpc_call_soma("prompts/list", json!({})).await
    }

    fn timeout_duration(&self) -> Duration {
        let ms = self
            .config
            .timeout_ms
            .unwrap_or(DEFAULT_MCP_HTTP_TIMEOUT_MS)
            .clamp(MIN_MCP_HTTP_TIMEOUT_MS, MAX_MCP_HTTP_TIMEOUT_MS);
        Duration::from_millis(ms)
    }

    fn redact_sensitive(&self, input: &str) -> String {
        let mut out = redact_mcp_output(input);
        out = redact_auth_header_values(&out);
        if let Some(cred) = &self.credential
            && !cred.0.is_empty()
        {
            out = out.replace(&cred.0, "[REDACTED]");
        }
        out
    }

    async fn rpc_call_soma(&self, method: &str, params: Value) -> Result<Value, SomaError> {
        match self.send_rpc(method, params).await {
            Ok(val) => Ok(val),
            Err(RpcCallError::InvalidRequest(msg)) => {
                Err(SomaError::InvalidRequest(self.redact_sensitive(&msg)))
            }
            Err(RpcCallError::JsonRpc { code, message }) => Err(SomaError::Io(
                self.redact_sensitive(&format!("MCP RPC error [{code}]: {message}")),
            )),
            Err(RpcCallError::Transport(msg)) => Err(SomaError::Io(self.redact_sensitive(&msg))),
        }
    }

    async fn initialize_once(&self, deadline: Duration) -> Result<Value, RpcCallError> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "axon-soma",
                    "version": SOMA_CORE_VERSION,
                }
            },
        });
        let body = serde_json::to_vec(&payload).map_err(|err| {
            RpcCallError::InvalidRequest(format!("failed to serialize JSON-RPC request: {err}"))
        })?;
        let started = Instant::now();
        let http_req = self.build_http_request(Bytes::from(body))?;
        let resp = self.execute_http(http_req, deadline).await?;
        self.capture_session_id(resp.headers());

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let remaining = deadline.saturating_sub(started.elapsed());

        if !status.is_success() {
            let err_bytes = collect_bounded_body(resp.into_body(), remaining).await?;
            let err_body = String::from_utf8_lossy(&err_bytes);
            return Err(RpcCallError::Transport(format!(
                "MCP HTTP server '{}' re-handshake initialize returned status {}: {}",
                self.config.name,
                status.as_u16(),
                self.redact_sensitive(&err_body)
            )));
        }

        if content_type.contains("text/event-stream") {
            self.decode_sse_response(resp.into_body(), req_id, remaining)
                .await
        } else {
            let bytes = collect_bounded_body(resp.into_body(), remaining).await?;
            let parsed: Value = serde_json::from_slice(&bytes).map_err(|err| {
                RpcCallError::Transport(format!("invalid JSON-RPC response body: {err}"))
            })?;
            parse_json_rpc_response(&parsed, req_id)
        }
    }

    fn capture_session_id(&self, headers: &http::HeaderMap) {
        if let Some(session_hdr) = headers
            .get(MCP_SESSION_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *self.session_id.write() = Some(session_hdr.to_string());
        }
    }

    async fn send_rpc(&self, method: &str, params: Value) -> Result<Value, RpcCallError> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        });
        let body = serde_json::to_vec(&payload).map_err(|err| {
            RpcCallError::InvalidRequest(format!("failed to serialize JSON-RPC request: {err}"))
        })?;
        let body_bytes = Bytes::from(body);

        let deadline = self.timeout_duration();
        let started = Instant::now();
        let had_session_initial = self.session_id().is_some();
        let mut rehandshook = false;
        let mut retry_attempt = 0u32;

        loop {
            let remaining = deadline.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(RpcCallError::Transport(format!(
                    "MCP HTTP request to '{}' timed out after {}ms",
                    self.config.name,
                    deadline.as_millis()
                )));
            }

            let http_req = self.build_http_request(body_bytes.clone())?;
            let resp = self.execute_http(http_req, remaining).await?;
            let status = resp.status();

            if (status == StatusCode::NOT_FOUND || status == StatusCode::GONE)
                && method != "initialize"
                && (had_session_initial || self.session_id().is_some())
                && !rehandshook
            {
                let rem_after_headers = deadline.saturating_sub(started.elapsed());
                let _ = collect_bounded_body(resp.into_body(), rem_after_headers).await;
                *self.session_id.write() = None;
                self.session_rehandshakes.fetch_add(1, Ordering::Relaxed);
                rehandshook = true;
                retry_attempt = 0;

                let rem_init = deadline.saturating_sub(started.elapsed());
                if rem_init.is_zero() {
                    return Err(RpcCallError::Transport(format!(
                        "MCP HTTP server '{}' session expired ({}) and timed out before re-handshake",
                        self.config.name,
                        status.as_u16()
                    )));
                }
                self.initialize_once(rem_init).await?;
                continue;
            }

            self.capture_session_id(resp.headers());

            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let retry_after_ms =
                parse_retry_after_ms(resp.headers(), self.retry_policy.max_backoff_ms);

            let remaining_after = deadline.saturating_sub(started.elapsed());
            if !status.is_success() {
                if is_retryable_http_status(status) && retry_attempt < self.retry_policy.max_retries
                {
                    let backoff_ms = retry_after_ms.unwrap_or_else(|| {
                        self.retry_policy
                            .initial_backoff_ms
                            .saturating_mul(1u64 << retry_attempt.min(10))
                            .min(self.retry_policy.max_backoff_ms)
                    });
                    let _ = collect_bounded_body(resp.into_body(), remaining_after).await;
                    let rem_sleep = deadline.saturating_sub(started.elapsed());
                    if backoff_ms == 0 || Duration::from_millis(backoff_ms) < rem_sleep {
                        retry_attempt = retry_attempt.saturating_add(1);
                        self.retry_count.fetch_add(1, Ordering::Relaxed);
                        if backoff_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        }
                        continue;
                    }
                    return Err(RpcCallError::Transport(format!(
                        "MCP HTTP server '{}' returned retryable status {} and exhausted timeout budget before retry #{}",
                        self.config.name,
                        status.as_u16(),
                        retry_attempt.saturating_add(1)
                    )));
                }

                let err_bytes = collect_bounded_body(resp.into_body(), remaining_after).await?;
                let err_body = String::from_utf8_lossy(&err_bytes);
                return Err(RpcCallError::Transport(format!(
                    "MCP HTTP server '{}' returned status {}: {}",
                    self.config.name,
                    status.as_u16(),
                    self.redact_sensitive(&err_body)
                )));
            }

            if content_type.contains("text/event-stream") {
                return self
                    .decode_sse_response(resp.into_body(), req_id, remaining_after)
                    .await;
            }
            let bytes = collect_bounded_body(resp.into_body(), remaining_after).await?;
            let parsed: Value = serde_json::from_slice(&bytes).map_err(|err| {
                RpcCallError::Transport(format!("invalid JSON-RPC response body: {err}"))
            })?;
            return parse_json_rpc_response(&parsed, req_id);
        }
    }

    fn build_http_request(&self, body: Bytes) -> Result<Request<Full<Bytes>>, RpcCallError> {
        let path_and_query = match self.url.query() {
            Some(q) => format!("{}?{q}", self.url.path()),
            None => self.url.path().to_string(),
        };
        let host = self
            .url
            .host_str()
            .ok_or_else(|| RpcCallError::InvalidRequest("MCP HTTP URL missing host".to_string()))?;
        let host_header = match self.url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };

        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(path_and_query)
            .header(HOST, host_header)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json");

        if let Some(cred) = &self.credential {
            let value = HeaderValue::from_str(&format!("Bearer {}", cred.0)).map_err(|_| {
                RpcCallError::InvalidRequest(
                    "invalid MCP HTTP authorization header value".to_string(),
                )
            })?;
            builder = builder.header(AUTHORIZATION, value);
        }

        if let Some(sid) = self.session_id()
            && !sid.is_empty()
        {
            let value = HeaderValue::from_str(&sid).map_err(|_| {
                RpcCallError::InvalidRequest("invalid Mcp-Session-Id header value".to_string())
            })?;
            builder = builder.header(HeaderName::from_static(MCP_SESSION_ID_HEADER), value);
        }

        builder.body(Full::new(body)).map_err(|err| {
            RpcCallError::Transport(format!("failed to build MCP HTTP request: {err}"))
        })
    }

    async fn execute_http(
        &self,
        request: Request<Full<Bytes>>,
        deadline: Duration,
    ) -> Result<Response<Incoming>, RpcCallError> {
        let port = self
            .url
            .port_or_known_default()
            .ok_or_else(|| RpcCallError::InvalidRequest("MCP HTTP URL missing port".to_string()))?;
        let is_https = self.url.scheme() == "https";
        let url_clone = self.url.clone();
        let tls_config = Arc::clone(&self.tls_config);

        timeout(deadline, async move {
            let tcp = match url_clone.host() {
                Some(url::Host::Ipv4(ip)) => TcpStream::connect((ip, port)).await,
                Some(url::Host::Ipv6(ip)) => TcpStream::connect((ip, port)).await,
                Some(url::Host::Domain(domain)) => TcpStream::connect((domain, port)).await,
                None => {
                    return Err(RpcCallError::InvalidRequest(
                        "MCP HTTP URL missing host".to_string(),
                    ));
                }
            }
            .map_err(|err| {
                RpcCallError::Transport(format!("MCP HTTP TCP connect failed: {err}"))
            })?;

            if is_https {
                let raw_host = url_clone
                    .host_str()
                    .ok_or_else(|| {
                        RpcCallError::InvalidRequest("MCP HTTP URL missing host".to_string())
                    })?
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_string();
                let server_name = ServerName::try_from(raw_host.clone()).map_err(|err| {
                    RpcCallError::Transport(
                        GatewayError::Tls(format!("invalid TLS server name '{raw_host}': {err}"))
                            .to_string(),
                    )
                })?;
                let connector = TlsConnector::from(tls_config);
                let tls_stream = connector.connect(server_name, tcp).await.map_err(|err| {
                    RpcCallError::Transport(format!("MCP HTTP TLS handshake failed: {err}"))
                })?;
                send_http1(tls_stream, request).await
            } else {
                send_http1(tcp, request).await
            }
        })
        .await
        .map_err(|_| {
            RpcCallError::Transport(format!(
                "MCP HTTP request to '{}' timed out after {}ms",
                self.config.name,
                deadline.as_millis()
            ))
        })?
    }

    async fn decode_sse_response(
        &self,
        mut body: Incoming,
        req_id: u64,
        deadline: Duration,
    ) -> Result<Value, RpcCallError> {
        let mut decoder = SseDecoder::with_max_frame_bytes(self.max_sse_frame_bytes);
        let mut total_bytes = 0usize;
        let started = Instant::now();

        loop {
            let remaining = deadline.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(RpcCallError::Transport(
                    "timed out reading MCP SSE response stream".to_string(),
                ));
            }
            let next_frame = timeout(remaining, body.frame()).await.map_err(|_| {
                RpcCallError::Transport("timed out reading MCP SSE response stream".to_string())
            })?;

            let Some(frame_res) = next_frame else {
                break;
            };
            let frame = frame_res
                .map_err(|err| RpcCallError::Transport(format!("MCP SSE read error: {err}")))?;
            if let Ok(data) = frame.into_data() {
                total_bytes = total_bytes.saturating_add(data.len());
                if total_bytes > MAX_MCP_HTTP_RESPONSE_BYTES {
                    return Err(RpcCallError::Transport(format!(
                        "MCP SSE response exceeded {MAX_MCP_HTTP_RESPONSE_BYTES} bytes"
                    )));
                }
                let events = decoder.feed(&data).map_err(|err| {
                    RpcCallError::Transport(format!(
                        "MCP SSE frame exceeded limit ({} bytes) or decode failed: {}",
                        self.max_sse_frame_bytes,
                        self.redact_sensitive(&err.to_string())
                    ))
                })?;
                for ev in &events {
                    if ev.data.len() > self.max_sse_frame_bytes {
                        return Err(RpcCallError::Transport(format!(
                            "MCP SSE frame exceeded maximum size of {} bytes",
                            self.max_sse_frame_bytes
                        )));
                    }
                }
                if let Some(matched) = find_matching_sse_response(events, req_id)? {
                    return Ok(matched);
                }
            }
        }

        if let Some(last) = decoder.finish().map_err(|err| {
            RpcCallError::Transport(format!(
                "MCP SSE finish error (frame cap {} bytes): {}",
                self.max_sse_frame_bytes,
                self.redact_sensitive(&err.to_string())
            ))
        })? {
            if last.data.len() > self.max_sse_frame_bytes {
                return Err(RpcCallError::Transport(format!(
                    "MCP SSE frame exceeded maximum size of {} bytes",
                    self.max_sse_frame_bytes
                )));
            }
            if let Some(matched) = find_matching_sse_response(vec![last], req_id)? {
                return Ok(matched);
            }
        }

        Err(RpcCallError::Transport(format!(
            "MCP SSE stream ended without a response matching request id {req_id}"
        )))
    }
}

fn is_retryable_http_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE
    )
}

fn parse_retry_after_ms(headers: &http::HeaderMap, max_backoff_ms: u64) -> Option<u64> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(secs.saturating_mul(1_000).min(max_backoff_ms))
}

fn redact_auth_header_values(input: &str) -> String {
    let mut out = redact_prefixed_auth_scheme(input, "basic ");
    for hdr_prefix in [
        "authorization:",
        "proxy-authorization:",
        "x-api-key:",
        "cookie:",
        "set-cookie:",
    ] {
        out = redact_header_line_value(&out, hdr_prefix);
    }
    out
}

fn redact_prefixed_auth_scheme(input: &str, scheme_with_space: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let lower = input.to_ascii_lowercase();
    while let Some(rel) = lower[cursor..].find(scheme_with_space) {
        let start = cursor + rel;
        let token_start = start + scheme_with_space.len();
        result.push_str(&input[cursor..token_start]);
        let rest = &input[token_start..];
        let token_len = rest
            .bytes()
            .take_while(|b| {
                !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b',' | b'}' | b')' | b']')
            })
            .count();
        if token_len >= 4 {
            result.push_str("[REDACTED]");
        } else {
            result.push_str(&input[token_start..token_start + token_len]);
        }
        cursor = token_start + token_len;
    }
    result.push_str(&input[cursor..]);
    result
}

fn redact_header_line_value(input: &str, header_prefix_lower: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let lower = input.to_ascii_lowercase();
    while let Some(rel) = lower[cursor..].find(header_prefix_lower) {
        let start = cursor + rel;
        let val_start = start + header_prefix_lower.len();
        result.push_str(&input[cursor..val_start]);
        let rest = &input[val_start..];
        let leading_ws = rest
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        result.push_str(&rest[..leading_ws]);
        let after_ws = &rest[leading_ws..];
        let val_len = after_ws
            .bytes()
            .take_while(|b| *b != b'\r' && *b != b'\n' && *b != b',' && *b != b'}')
            .count();
        if val_len > 0 {
            result.push_str("[REDACTED]");
        }
        cursor = val_start + leading_ws + val_len;
    }
    result.push_str(&input[cursor..]);
    result
}

async fn send_http1<S>(
    stream: S,
    request: Request<Full<Bytes>>,
) -> Result<Response<Incoming>, RpcCallError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|err| RpcCallError::Transport(format!("HTTP/1.1 handshake failed: {err}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .send_request(request)
        .await
        .map_err(|err| RpcCallError::Transport(format!("HTTP/1.1 request failed: {err}")))
}

async fn collect_bounded_body(
    mut body: Incoming,
    deadline: Duration,
) -> Result<Vec<u8>, RpcCallError> {
    let mut out = Vec::new();
    let started = Instant::now();
    loop {
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(RpcCallError::Transport(
                "timed out reading MCP HTTP response body".to_string(),
            ));
        }
        let next_frame = timeout(remaining, body.frame()).await.map_err(|_| {
            RpcCallError::Transport("timed out reading MCP HTTP response body".to_string())
        })?;
        let Some(frame_res) = next_frame else {
            break;
        };
        let frame = frame_res
            .map_err(|err| RpcCallError::Transport(format!("MCP HTTP body read error: {err}")))?;
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > MAX_MCP_HTTP_RESPONSE_BYTES {
                return Err(RpcCallError::Transport(format!(
                    "MCP HTTP response body exceeded {MAX_MCP_HTTP_RESPONSE_BYTES} bytes"
                )));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(out)
}

fn find_matching_sse_response(
    events: Vec<SseEvent>,
    req_id: u64,
) -> Result<Option<Value>, RpcCallError> {
    for ev in events {
        let trimmed = ev.data.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
            RpcCallError::Transport(format!("invalid JSON in MCP SSE event: {err}"))
        })?;
        let Some(obj) = parsed.as_object() else {
            continue;
        };
        let Some(id_val) = obj.get("id").filter(|v| !v.is_null()) else {
            // Skip JSON-RPC notifications without an id.
            continue;
        };
        if !matches_rpc_id(id_val, req_id) {
            continue;
        }
        return parse_json_rpc_response(&parsed, req_id).map(Some);
    }
    Ok(None)
}

fn matches_rpc_id(id_val: &Value, expected: u64) -> bool {
    id_val.as_u64() == Some(expected) || id_val.as_str().is_some_and(|s| s == expected.to_string())
}

fn parse_json_rpc_response(parsed: &Value, expected_id: u64) -> Result<Value, RpcCallError> {
    let Some(obj) = parsed.as_object() else {
        return Err(RpcCallError::Transport(
            "expected JSON-RPC object response".to_string(),
        ));
    };
    if let Some(id_val) = obj.get("id").filter(|v| !v.is_null())
        && !matches_rpc_id(id_val, expected_id)
    {
        return Err(RpcCallError::Transport(format!(
            "JSON-RPC response id mismatch: expected {expected_id}"
        )));
    }
    if let Some(err_obj) = obj.get("error") {
        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown RPC error")
            .to_string();
        return Err(RpcCallError::JsonRpc { code, message });
    }
    if let Some(result) = obj.get("result") {
        return Ok(result.clone());
    }
    Err(RpcCallError::Transport(
        "JSON-RPC response missing both 'result' and 'error'".to_string(),
    ))
}

fn extract_mcp_result_text(result: &Value) -> String {
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_string());
            } else {
                parts.push(item.to_string());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::future::Future;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::Arc;

    use http::{Request, Response, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use parking_lot::Mutex;
    use tokio::net::TcpListener;

    use super::*;

    type BoxRespFuture = Pin<Box<dyn Future<Output = Response<Full<Bytes>>> + Send>>;

    async fn spawn_mock_mcp_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(Request<Incoming>) -> BoxRespFuture + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr: SocketAddr = listener.local_addr().expect("local addr");
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let fut = h(req);
                        async move { Ok::<_, Infallible>(fut.await) }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        (format!("http://{addr}/mcp"), task)
    }

    async fn read_req_json(req: Request<Incoming>) -> (http::HeaderMap, Value) {
        let headers = req.headers().clone();
        let bytes = req
            .into_body()
            .collect()
            .await
            .expect("collect req body")
            .to_bytes();
        let val: Value = serde_json::from_slice(&bytes).expect("parse req json");
        (headers, val)
    }

    #[tokio::test]
    async fn json_initialize_session_propagation_list_tools_and_call_tool() {
        let seen_sessions: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_sessions);

        let (url, server_task) = spawn_mock_mcp_server(move |req| {
            let seen = Arc::clone(&seen_clone);
            Box::pin(async move {
                let (headers, body) = read_req_json(req).await;
                let incoming_sid = headers
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string);
                seen.lock().push(incoming_sid);

                let id = body.get("id").cloned().unwrap_or(json!(1));
                let method = body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                match method {
                    "initialize" => {
                        let resp_body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-03-26",
                                "serverInfo": { "name": "mock-mcp", "version": "1.0" },
                                "capabilities": { "tools": {} }
                            }
                        });
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "application/json")
                            .header("mcp-session-id", "sess-abc-123")
                            .body(Full::new(Bytes::from(resp_body.to_string())))
                            .expect("build response")
                    }
                    "tools/list" => {
                        let resp_body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [
                                    {
                                        "name": "docs_search",
                                        "description": "Search remote docs",
                                        "inputSchema": { "type": "object" },
                                        "annotations": { "readOnlyHint": true }
                                    }
                                ]
                            }
                        });
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(resp_body.to_string())))
                            .expect("build response")
                    }
                    "tools/call" => {
                        let arg_q = body["params"]["arguments"]["q"].as_str().unwrap_or("none");
                        let resp_body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [
                                    { "type": "text", "text": format!("found: {arg_q}") }
                                ],
                                "isError": false
                            }
                        });
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(resp_body.to_string())))
                            .expect("build response")
                    }
                    other => panic!("unexpected method: {other}"),
                }
            })
        })
        .await;

        let client = McpHttpClient::new_with_env_lookup(
            McpHttpConfig {
                name: "docs".to_string(),
                url,
                auth_env: None,
                timeout_ms: Some(5_000),
                read_only_hint: true,
            },
            |_| None,
        )
        .expect("create client");

        assert_eq!(client.session_id(), None);

        let init = client.initialize().await.expect("initialize");
        assert_eq!(init["serverInfo"]["name"], "mock-mcp");
        assert_eq!(client.session_id().as_deref(), Some("sess-abc-123"));

        let tools = client.list_tools().await.expect("list_tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "docs_search");
        assert_eq!(tools[0].access_mode, ToolAccessMode::ReadOnly);

        let out = client
            .call_tool("docs_search", json!({ "q": "rustls" }))
            .await
            .expect("call_tool");
        assert!(out.ok);
        assert_eq!(out.output_text, "found: rustls");
        assert_eq!(out.error, None);

        let recorded = seen_sessions.lock().clone();
        assert_eq!(
            recorded,
            vec![
                None,
                Some("sess-abc-123".to_string()),
                Some("sess-abc-123".to_string()),
            ]
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn sse_text_event_stream_response_decoding() {
        let (url, server_task) = spawn_mock_mcp_server(move |req| {
            Box::pin(async move {
                let (_headers, body) = read_req_json(req).await;
                let id = body.get("id").cloned().unwrap_or(json!(1));
                let sse_payload = format!(
                    concat!(
                        "event: message\n",
                        "data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"pct\":50}}}}\n\n",
                        "event: message\n",
                        "data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"sse-ok\"}}]}}}}\n\n"
                    ),
                    id = id
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
                    .header("mcp-session-id", "sse-sess-9")
                    .body(Full::new(Bytes::from(sse_payload)))
                    .expect("build sse response")
            })
        })
        .await;

        let client = McpHttpClient::new_with_env_lookup(
            McpHttpConfig {
                name: "sse-srv".to_string(),
                url,
                auth_env: None,
                timeout_ms: Some(5_000),
                read_only_hint: false,
            },
            |_| None,
        )
        .expect("create client");

        let out = client
            .call_tool("stream_tool", json!({}))
            .await
            .expect("call_tool over sse");
        assert!(out.ok);
        assert_eq!(out.output_text, "sse-ok");
        assert_eq!(client.session_id().as_deref(), Some("sse-sess-9"));

        server_task.abort();
    }

    #[tokio::test]
    async fn auth_header_redaction_and_disconnect_handling() {
        let captured_auth: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let auth_clone = Arc::clone(&captured_auth);
        let secret_val = "unit-test-val-1";

        let (url, server_task) = spawn_mock_mcp_server(move |req| {
            let auth_slot = Arc::clone(&auth_clone);
            Box::pin(async move {
                let auth_hdr = req
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string);
                *auth_slot.lock() = auth_hdr.clone();

                // Echo the auth value in an error body to verify redaction.
                let leaked = format!(
                    "unauthorized with credential {}",
                    auth_hdr.unwrap_or_default()
                );
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .header(CONTENT_TYPE, "text/plain")
                    .body(Full::new(Bytes::from(leaked)))
                    .expect("build error response")
            })
        })
        .await;

        let client = McpHttpClient::new_with_env_lookup(
            McpHttpConfig {
                name: "secure-srv".to_string(),
                url: url.clone(),
                auth_env: Some("TEST_MCP_CRED".to_string()),
                timeout_ms: Some(5_000),
                read_only_hint: false,
            },
            move |key| {
                if key == "TEST_MCP_CRED" {
                    Some(secret_val.to_string())
                } else {
                    None
                }
            },
        )
        .expect("create client");

        // Debug output must never expose the credential value.
        let debug_str = format!("{client:?}");
        assert!(!debug_str.contains(secret_val));
        assert!(debug_str.contains("[REDACTED]"));

        // Error messages must never expose the credential value.
        let err = client.initialize().await.expect_err("expected 401 error");
        let err_text = err.to_string();
        assert!(
            !err_text.contains(secret_val),
            "error leaked credential: {err_text}"
        );
        assert!(err_text.contains("[REDACTED]"));
        assert_eq!(
            captured_auth.lock().as_deref(),
            Some("Bearer unit-test-val-1")
        );

        server_task.abort();

        // Disconnect / abrupt close handling.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind disconnect listener");
        let drop_addr = listener.local_addr().expect("local addr");
        let drop_task = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });

        let drop_client = McpHttpClient::new_with_env_lookup(
            McpHttpConfig {
                name: "drop-srv".to_string(),
                url: format!("http://{drop_addr}/mcp"),
                auth_env: None,
                timeout_ms: Some(2_000),
                read_only_hint: false,
            },
            |_| None,
        )
        .expect("create drop client");

        let call_err = drop_client
            .call_tool("ping", json!({}))
            .await
            .expect_err("expected disconnect error");
        assert!(matches!(
            call_err,
            McpCallError::Degraded { ref extension_id, .. } if extension_id == "drop-srv"
        ));

        let _ = drop_task.await;
    }

    #[tokio::test]
    async fn list_resources_read_resource_and_list_prompts() {
        let (url, server_task) = spawn_mock_mcp_server(move |req| {
            Box::pin(async move {
                let (_headers, body) = read_req_json(req).await;
                let id = body.get("id").cloned().unwrap_or(json!(1));
                let method = body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                let result = match method {
                    "resources/list" => json!({
                        "resources": [{ "uri": "file:///README.md", "name": "README" }]
                    }),
                    "resources/read" => {
                        let uri = body["params"]["uri"].as_str().unwrap_or("");
                        json!({
                            "contents": [{ "uri": uri, "text": "# Hello" }]
                        })
                    }
                    "prompts/list" => json!({
                        "prompts": [{ "name": "summarize", "description": "Summarize input" }]
                    }),
                    other => panic!("unexpected method: {other}"),
                };

                let resp_body = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from(resp_body.to_string())))
                    .expect("build response")
            })
        })
        .await;

        let client = McpHttpClient::new_with_env_lookup(
            McpHttpConfig {
                name: "res-srv".to_string(),
                url,
                auth_env: None,
                timeout_ms: Some(5_000),
                read_only_hint: true,
            },
            |_| None,
        )
        .expect("create client");

        let resources = client.list_resources().await.expect("list_resources");
        assert_eq!(resources["resources"][0]["uri"], "file:///README.md");

        let read = client
            .read_resource("file:///README.md")
            .await
            .expect("read_resource");
        assert_eq!(read["contents"][0]["text"], "# Hello");

        let prompts = client.list_prompts().await.expect("list_prompts");
        assert_eq!(prompts["prompts"][0]["name"], "summarize");

        server_task.abort();
    }
}
