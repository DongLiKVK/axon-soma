//! Managed sandbox policy helpers extracted from `sandbox/managed.rs` (W4-B2).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::SomaError;

/// Default loopback endpoint for the local `axon-rs` daemon.
pub const DEFAULT_MANAGED_SANDBOX_ENDPOINT: &str = "http://127.0.0.1:4771";
/// Default minimal OCI container image for `container_strict` / L3 container fallback.
pub const DEFAULT_CONTAINER_IMAGE: &str = "alpine:3.20";
/// Default Job Object limits requested from `axon-rs`.
pub const DEFAULT_MANAGED_ACTIVE_PROCESSES: u32 = 32;
pub const DEFAULT_MANAGED_MEMORY_MIB: usize = 1024;
pub const DEFAULT_MANAGED_CPU_PERCENT: u32 = 50;

/// Active backend channel chosen by [`crate::sandbox::probe_sandbox_with_config`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedChannel {
    DaemonHttp { endpoint: String },
    SidecarCli { helper_path: PathBuf },
    ContainerOci { runtime: String, image: String },
}

/// Resource caps forwarded to `axon-rs` Windows Job Object or OCI container flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedSandboxLimits {
    pub active_processes: u32,
    pub memory_mib: usize,
    pub cpu_percent: u32,
}

impl Default for ManagedSandboxLimits {
    fn default() -> Self {
        Self {
            active_processes: DEFAULT_MANAGED_ACTIVE_PROCESSES,
            memory_mib: DEFAULT_MANAGED_MEMORY_MIB,
            cpu_percent: DEFAULT_MANAGED_CPU_PERCENT,
        }
    }
}

/// Configuration controlling dual-channel LPAC+Job and L3 OCI container routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedSandboxConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_path: Option<PathBuf>,
    #[serde(default)]
    pub allow_container_fallback: bool,
    #[serde(default = "default_container_image")]
    pub container_image: String,
    #[serde(default)]
    pub limits: ManagedSandboxLimits,
    /// When `true`, skips implicit `PATH` / sibling discovery for `axon.exe`.
    #[serde(default)]
    pub disable_implicit_helper_discovery: bool,
    /// When `true`, skips probing `docker` / `podman`.
    #[serde(default)]
    pub disable_container_probe: bool,
}

fn default_container_image() -> String {
    DEFAULT_CONTAINER_IMAGE.to_string()
}

impl Default for ManagedSandboxConfig {
    fn default() -> Self {
        Self {
            daemon_endpoint: Some(DEFAULT_MANAGED_SANDBOX_ENDPOINT.to_string()),
            auth_token: None,
            helper_path: None,
            allow_container_fallback: false,
            container_image: default_container_image(),
            limits: ManagedSandboxLimits::default(),
            disable_implicit_helper_discovery: false,
            disable_container_probe: false,
        }
    }
}

impl ManagedSandboxConfig {
    /// Builds configuration from process environment variables with safe loopback defaults.
    #[must_use]
    pub fn from_env() -> Self {
        let disable_daemon = env_truthy("SOMA_SANDBOX_DISABLE_DAEMON");
        let disable_helper = env_truthy("SOMA_SANDBOX_DISABLE_HELPER");

        let daemon_endpoint = if disable_daemon {
            None
        } else {
            env_non_empty("SOMA_SANDBOX_ENDPOINT_URL")
                .or_else(|| Some(DEFAULT_MANAGED_SANDBOX_ENDPOINT.to_string()))
        };
        let auth_token =
            env_non_empty("SOMA_SANDBOX_AUTH_TOKEN").or_else(|| env_non_empty("AXON_MCP_TOKEN"));
        let helper_path = if disable_helper {
            None
        } else {
            env_non_empty("SOMA_SANDBOX_HELPER").map(PathBuf::from)
        };
        let allow_container_fallback = env_truthy("SOMA_SANDBOX_CONTAINER_FALLBACK");
        let container_image =
            env_non_empty("SOMA_SANDBOX_CONTAINER_IMAGE").unwrap_or_else(default_container_image);

        Self {
            daemon_endpoint,
            auth_token,
            helper_path,
            allow_container_fallback,
            container_image,
            limits: ManagedSandboxLimits::default(),
            disable_implicit_helper_discovery: disable_helper,
            disable_container_probe: false,
        }
    }

    /// Disables all managed/container backends (used for deterministic fail-closed testing).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            daemon_endpoint: None,
            auth_token: None,
            helper_path: None,
            allow_container_fallback: false,
            container_image: default_container_image(),
            limits: ManagedSandboxLimits::default(),
            disable_implicit_helper_discovery: true,
            disable_container_probe: true,
        }
    }
}

/// Result returned from a managed `axon_lpac_job` execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedExecResult {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub killed_by_job: bool,
    pub acl_grant_ms: u64,
    pub cleanup_state: String,
    pub backend: String,
    pub limits_applied: ManagedSandboxLimits,
    pub duration_ms: u64,
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_truthy(key: &str) -> bool {
    env_non_empty(key)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

pub(crate) fn parse_loopback_addr(endpoint: &str) -> Option<(SocketAddr, String, u16)> {
    let url = Url::parse(endpoint.trim()).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?;
    let ip = match host {
        "127.0.0.1" | "localhost" => "127.0.0.1",
        "::1" | "[::1]" => "::1",
        _ => return None,
    };
    let port = url.port().unwrap_or(80);
    let addr: SocketAddr = format!("{ip}:{port}").parse().ok()?;
    Some((addr, host.to_string(), port))
}

/// Returns `true` when `err` represents an HTTP 401/403 authentication rejection from the managed daemon.
#[must_use]
pub fn is_daemon_auth_error(err: &SomaError) -> bool {
    matches!(
        err,
        SomaError::Io(msg)
            if msg.contains("returned HTTP 401") || msg.contains("returned HTTP 403")
    )
}

/// Returns `true` when the managed LPAC+Job backend rejected a workspace solely because it
/// exceeded the recursive ACL precheck entry cap (never matches escaping junctions, UNC paths,
/// forbidden roots, or general sandbox failures).
#[must_use]
pub fn is_daemon_acl_limit_error(err: &SomaError) -> bool {
    let SomaError::Io(msg) = err else {
        return false;
    };
    let lower = msg.to_ascii_lowercase();
    lower.contains("workspace_too_large_for_acl")
        || (lower.contains("refuse broad acl grant") && lower.contains("exceeds"))
        || lower.contains("sandbox acl precheck rejected directory exceeding")
}

pub(crate) fn resolve_daemon_auth_token(
    config: &ManagedSandboxConfig,
    port: u16,
) -> Option<String> {
    if let Some(ref tok) = config.auth_token
        && !tok.trim().is_empty()
    {
        return Some(tok.trim().to_string());
    }
    if let Some(tok) = env_non_empty("SOMA_SANDBOX_AUTH_TOKEN") {
        return Some(tok);
    }
    if let Some(tok) = env_non_empty("AXON_MCP_TOKEN") {
        return Some(tok);
    }
    let home = env_non_empty("USERPROFILE").or_else(|| env_non_empty("HOME"))?;
    let meta_path = Path::new(&home)
        .join(".axon-rs")
        .join(format!("daemon-{port}.json"));
    let raw = std::fs::read_to_string(meta_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("controlToken")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
