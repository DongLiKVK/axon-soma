use std::fmt;
use std::time::Duration;

use http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::SomaError;

/// Default loopback endpoint of the `axon-rs` native compute pool daemon.
pub const DEFAULT_AXON_ENGINE_URL: &str = "http://127.0.0.1:4771";

/// Default request timeout for `axon-rs` engine RPC calls (ms).
pub const DEFAULT_AXON_ENGINE_TIMEOUT_MS: u64 = 30_000;

/// Loopback-only connection configuration for the `axon-rs` compute engine daemon.
#[derive(Clone, PartialEq, Eq)]
pub struct AxonEngineConfig {
    pub base_url: String,
    pub mcp_token: Option<String>,
    pub timeout_ms: u64,
}

impl Default for AxonEngineConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_AXON_ENGINE_URL.to_string(),
            mcp_token: None,
            timeout_ms: DEFAULT_AXON_ENGINE_TIMEOUT_MS,
        }
    }
}

impl fmt::Debug for AxonEngineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_repr = if self.mcp_token.is_some() {
            Some("[REDACTED]")
        } else {
            None
        };
        f.debug_struct("AxonEngineConfig")
            .field("base_url", &self.base_url)
            .field("mcp_token", &token_repr)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl AxonEngineConfig {
    /// Validates that `base_url` uses `http` over a loopback host and `timeout_ms > 0`.
    pub fn validate(&self) -> Result<Url, SomaError> {
        if self.timeout_ms == 0 {
            return Err(SomaError::InvalidRequest(
                "axon engine timeout_ms must be greater than zero".to_string(),
            ));
        }
        let parsed = Url::parse(self.base_url.trim()).map_err(|err| {
            SomaError::InvalidRequest(format!("invalid axon engine base_url: {err}"))
        })?;
        if parsed.scheme() != "http" {
            return Err(SomaError::InvalidRequest(format!(
                "unsupported axon engine scheme '{}'; loopback http is required",
                parsed.scheme()
            )));
        }
        match parsed.host_str() {
            Some("127.0.0.1" | "::1" | "[::1]" | "localhost") => Ok(parsed),
            Some(host) => Err(SomaError::NonLoopbackBindForbidden(host.to_string())),
            None => Err(SomaError::InvalidRequest(
                "axon engine base_url missing host".to_string(),
            )),
        }
    }
}

/// Response from `GET /health` on `axon-rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonEngineHealth {
    pub ok: bool,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub pid: u64,
    #[serde(default)]
    pub writer_enabled: bool,
}

/// Response from `GET /api/status` on `axon-rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonEngineStatus {
    pub ok: bool,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub pid: u64,
    #[serde(default)]
    pub writer_enabled: bool,
    #[serde(default)]
    pub active_jobs: usize,
    #[serde(default)]
    pub running_jobs: usize,
    #[serde(default)]
    pub queued_jobs: usize,
    #[serde(default)]
    pub active_missions: usize,
    #[serde(default)]
    pub free_readonly_idle: usize,
    #[serde(default)]
    pub free_writer_idle: usize,
    #[serde(default)]
    pub healthy_free_writer_idle: usize,
    #[serde(default)]
    pub pool: serde_json::Value,
}

fn default_role() -> String {
    "readonly".to_string()
}

fn default_max_cost_tier() -> String {
    "free_pool".to_string()
}

fn default_true() -> bool {
    true
}

/// Parameters forwarded to `axon_dispatch` over `POST /mcp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxonDispatchParams {
    pub prompt: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default = "default_max_cost_tier")]
    pub max_cost_tier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_key: Option<String>,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default = "default_true")]
    pub async_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_worktree: Option<bool>,
}

impl Default for AxonDispatchParams {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            role: default_role(),
            max_cost_tier: default_max_cost_tier(),
            workspace_key: None,
            owned_files: Vec::new(),
            async_mode: true,
            isolation: None,
            keep_worktree: None,
        }
    }
}

/// Pure-Rust HTTP/1.1 + MCP client connecting `soma-core` directly to `axon-rs` (4771).
#[derive(Debug, Clone)]
pub struct AxonEngineClient {
    config: AxonEngineConfig,
    base_url: Url,
}

impl AxonEngineClient {
    /// Validates `config` and constructs a loopback engine client.
    pub fn new(config: AxonEngineConfig) -> Result<Self, SomaError> {
        let base_url = config.validate()?;
        Ok(Self { config, base_url })
    }

    /// Returns the validated [`AxonEngineConfig`].
    #[must_use]
    pub fn config(&self) -> &AxonEngineConfig {
        &self.config
    }

    /// Calls `GET /health`.
    pub async fn health(&self) -> Result<AxonEngineHealth, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/health", None).await?;
        decode_json_response(status, &bytes, "axon-rs /health")
    }

    /// Calls `GET /api/status`.
    pub async fn status(&self) -> Result<AxonEngineStatus, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/api/status", None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/status")
    }

    /// Calls `GET /api/jobs`.
    pub async fn list_jobs(&self) -> Result<serde_json::Value, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/api/jobs", None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/jobs")
    }

    /// Invokes an MCP tool via `POST /mcp` JSON-RPC 2.0 `tools/call`.
    pub async fn call_mcp_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, SomaError> {
        let rpc_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        let body = serde_json::to_vec(&rpc_req)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        let (status, bytes) = self.http_request(Method::POST, "/mcp", Some(body)).await?;
        let rpc: serde_json::Value = decode_json_response(status, &bytes, "axon-rs /mcp")?;

        if let Some(err) = rpc.get("error") {
            let msg = err
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            return Err(SomaError::Io(format!("axon-rs MCP error: {msg}")));
        }
        let result = rpc
            .get("result")
            .ok_or_else(|| SomaError::Serialization("axon-rs /mcp missing result".to_string()))?;
        if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
            let detail = extract_content_text(result).unwrap_or_else(|| result.to_string());
            return Err(SomaError::InvalidRequest(format!(
                "axon-rs tool '{tool_name}' failed: {detail}"
            )));
        }
        if let Some(structured) = result.get("structuredContent") {
            return Ok(structured.clone());
        }
        if let Some(text) = extract_content_text(result) {
            return serde_json::from_str(&text).or(Ok(serde_json::Value::String(text)));
        }
        Ok(result.clone())
    }

    /// Dispatches a task to `axon-rs` via `axon_dispatch` (defaults to `free_pool`).
    pub async fn dispatch(
        &self,
        params: AxonDispatchParams,
    ) -> Result<serde_json::Value, SomaError> {
        if params.prompt.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "dispatch prompt must not be empty".to_string(),
            ));
        }
        let is_writer = params.role == "writer";
        if is_writer {
            if params.owned_files.is_empty() || params.owned_files.len() > 32 {
                return Err(SomaError::InvalidRequest(
                    "writer dispatch requires 1..=32 owned_files".to_string(),
                ));
            }
            if params.owned_files.iter().any(|path| path.trim().is_empty()) {
                return Err(SomaError::InvalidRequest(
                    "writer dispatch owned_files must not contain blank entries".to_string(),
                ));
            }
        }
        let mut args = serde_json::json!({
            "prompt": params.prompt,
            "role": params.role,
            "maxCostTier": params.max_cost_tier,
            "async": params.async_mode,
        });
        if let Some(ws) = params.workspace_key {
            args["workspaceKey"] = serde_json::Value::String(ws);
        }
        if !params.owned_files.is_empty() {
            args["ownedFiles"] = serde_json::json!(params.owned_files);
        }
        if is_writer {
            args["isolation"] = serde_json::json!("worktree");
            args["keepWorktree"] = serde_json::json!(true);
        } else {
            if let Some(isolation) = params.isolation {
                args["isolation"] = serde_json::Value::String(isolation);
            }
            if let Some(keep_worktree) = params.keep_worktree {
                args["keepWorktree"] = serde_json::Value::Bool(keep_worktree);
            }
        }
        self.call_mcp_tool("axon_dispatch", args).await
    }

    /// Queries a single job receipt via `axon_job_status`.
    pub async fn job_status(&self, job_id: &str) -> Result<serde_json::Value, SomaError> {
        if job_id.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "job_id must not be empty".to_string(),
            ));
        }
        self.call_mcp_tool("axon_job_status", serde_json::json!({ "jobId": job_id }))
            .await
    }

    /// Waits for tracked jobs via `axon_wait`.
    pub async fn wait_jobs(
        &self,
        job_ids: &[String],
        mode: &str,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, SomaError> {
        self.call_mcp_tool(
            "axon_wait",
            serde_json::json!({
                "jobIds": job_ids,
                "mode": mode,
                "timeoutMs": timeout_ms,
            }),
        )
        .await
    }

    /// Submits an end-to-end mission via `axon_mission`.
    pub async fn dispatch_mission(
        &self,
        goal: &str,
        workspace_key: &str,
        max_cost_tier: &str,
    ) -> Result<serde_json::Value, SomaError> {
        self.call_mcp_tool(
            "axon_mission",
            serde_json::json!({
                "goal": goal,
                "workspaceKey": workspace_key,
                "maxCostTier": max_cost_tier,
            }),
        )
        .await
    }

    async fn http_request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Bytes), SomaError> {
        let host = self
            .base_url
            .host_str()
            .ok_or_else(|| SomaError::InvalidRequest("missing engine host".to_string()))?
            .to_string();
        let port = self.base_url.port_or_known_default().unwrap_or(4771);
        let connect_host = host.trim_matches(['[', ']']).to_string();
        let host_header = format!("{host}:{port}");
        let deadline = Duration::from_millis(self.config.timeout_ms);

        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, host_header);
        if json_body.is_some() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(tok) = self.config.mcp_token.as_deref() {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                let value = HeaderValue::from_str(&format!("Bearer {trimmed}")).map_err(|err| {
                    SomaError::InvalidRequest(format!("invalid engine auth header: {err}"))
                })?;
                builder = builder.header(AUTHORIZATION, value);
            }
        }
        let payload = json_body.map(Bytes::from).unwrap_or_default();
        let request = builder
            .body(Full::new(payload))
            .map_err(|err| SomaError::Io(format!("failed to build engine request: {err}")))?;

        timeout(deadline, async move {
            let tcp = TcpStream::connect((connect_host.as_str(), port))
                .await
                .map_err(|err| {
                    SomaError::Io(format!(
                        "failed connecting to axon-rs engine at {connect_host}:{port}: {err}"
                    ))
                })?;
            let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
                .await
                .map_err(|err| SomaError::Io(format!("engine HTTP/1.1 handshake failed: {err}")))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(request)
                .await
                .map_err(|err| SomaError::Io(format!("engine HTTP/1.1 request failed: {err}")))?;
            let status = resp.status();
            let body = resp
                .into_body()
                .collect()
                .await
                .map_err(|err| SomaError::Io(format!("failed reading engine response: {err}")))?
                .to_bytes();
            Ok((status, body))
        })
        .await
        .map_err(|_| {
            SomaError::Io(format!(
                "axon-rs engine request timed out after {}ms",
                self.config.timeout_ms
            ))
        })?
    }
}

fn decode_json_response<T: serde::de::DeserializeOwned>(
    status: StatusCode,
    bytes: &[u8],
    label: &str,
) -> Result<T, SomaError> {
    if !status.is_success() {
        let body = String::from_utf8_lossy(bytes);
        return Err(SomaError::Io(format!(
            "{label} returned HTTP {}: {body}",
            status.as_u16()
        )));
    }
    serde_json::from_slice(bytes)
        .map_err(|err| SomaError::Serialization(format!("failed decoding {label} response: {err}")))
}

fn extract_content_text(result: &serde_json::Value) -> Option<String> {
    result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}
