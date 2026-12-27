//! Managed OS kernel sandbox routing: Windows LPAC+Job (via `axon-rs :4771` HTTP or Sidecar CLI)
//! and L3 OCI container escape hatch (`docker` / `podman`).
//!
//! Strictly `#![forbid(unsafe_code)]` with zero external crate dependencies beyond `soma-core`'s
//! existing workspace set.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axon_gateway::CancelToken;
use serde::Serialize;
use uuid::Uuid;

use crate::SomaError;
use crate::sandbox::{SandboxProbeReport, SandboxProfile};

pub use super::managed_policy::{
    DEFAULT_CONTAINER_IMAGE, DEFAULT_MANAGED_ACTIVE_PROCESSES, DEFAULT_MANAGED_CPU_PERCENT,
    DEFAULT_MANAGED_MEMORY_MIB, DEFAULT_MANAGED_SANDBOX_ENDPOINT, ManagedChannel,
    ManagedExecResult, ManagedSandboxConfig, ManagedSandboxLimits, is_daemon_acl_limit_error,
    is_daemon_auth_error,
};
pub(crate) use super::managed_policy::{parse_loopback_addr, resolve_daemon_auth_token};

const HTTP_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const SIDECAR_POLL_INTERVAL: Duration = Duration::from_millis(15);

#[derive(Debug, Clone, Serialize)]
struct ManagedExecWireSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    exec_id: Option<String>,
    workspace_root: PathBuf,
    command: String,
    profile: &'static str,
    limits: ManagedSandboxLimits,
    timeout_ms: u64,
    max_output_bytes: usize,
    env_allowlist: BTreeMap<String, String>,
}

fn http_loopback_json(
    addr: SocketAddr,
    host_header: &str,
    port: u16,
    method: &str,
    path: &str,
    auth_token: Option<&str>,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, String), SomaError> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(3)))
        .map_err(|e| SomaError::Io(format!("connect {addr}: {e}")))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);

    let payload = body.unwrap_or(&[]);
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host_header}:{port}\r\nConnection: close\r\n");
    if let Some(tok) = auth_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if !payload.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| SomaError::Io(format!("write HTTP header: {e}")))?;
    if !payload.is_empty() {
        stream
            .write_all(payload)
            .map_err(|e| SomaError::Io(format!("write HTTP body: {e}")))?;
    }

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| SomaError::Io(format!("read HTTP response: {e}")))?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body_str) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| SomaError::Io("malformed HTTP response from sandbox daemon".to_string()))?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let decoded_body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked_body(body_str)
    } else {
        body_str.to_string()
    };
    Ok((status, decoded_body))
}

fn decode_chunked_body(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((len_line, after_len)) = rest.split_once("\r\n") {
        let len_hex = len_line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(len_hex, 16) else {
            break;
        };
        if len == 0 || after_len.len() < len {
            break;
        }
        out.push_str(&after_len[..len]);
        rest = after_len[len..]
            .strip_prefix("\r\n")
            .unwrap_or(&after_len[len..]);
    }
    out
}

/// Probes `GET /api/sandbox/probe` on the configured loopback `axon-rs` daemon.
#[must_use]
pub fn probe_daemon_sandbox(config: &ManagedSandboxConfig) -> Option<String> {
    let endpoint = config.daemon_endpoint.as_deref()?;
    let (addr, host, port) = parse_loopback_addr(endpoint)?;
    let (status, body) = http_loopback_json(
        addr,
        &host,
        port,
        "GET",
        "/api/sandbox/probe",
        None,
        None,
        HTTP_PROBE_TIMEOUT,
    )
    .ok()?;
    if status != 200 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(&body).ok()?;
    let kernel_enforced = val
        .get("kernel_enforced")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let ok = val
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let backend = val
        .get("backend")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let auth_required = val
        .get("auth_required")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if auth_required && resolve_daemon_auth_token(config, port).is_none() {
        return None;
    }
    if ok && kernel_enforced && backend == "axon_lpac_job" {
        Some(endpoint.to_string())
    } else {
        None
    }
}

static HELPER_PROBE_CACHE: Mutex<Option<(PathBuf, bool)>> = Mutex::new(None);

fn discover_helper_candidates(config: &ManagedSandboxConfig) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(ref explicit) = config.helper_path {
        out.push(explicit.clone());
        return out;
    }
    if config.disable_implicit_helper_discovery {
        return out;
    }
    let names = if cfg!(windows) {
        &["axon.exe", "axon-sandbox-helper.exe"][..]
    } else {
        &["axon", "axon-sandbox-helper"][..]
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for name in names {
            let p = dir.join(name);
            if p.is_file() {
                out.push(p);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let p = dir.join(name);
                if p.is_file() && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// Probes candidate Sidecar helper binaries via `sandbox-probe --json`.
#[must_use]
pub fn probe_sidecar_helper(config: &ManagedSandboxConfig) -> Option<PathBuf> {
    for candidate in discover_helper_candidates(config) {
        if !candidate.is_file() {
            continue;
        }
        let canon = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if let Ok(guard) = HELPER_PROBE_CACHE.lock()
            && let Some((ref cached_path, ok)) = *guard
            && cached_path == &canon
        {
            if ok {
                return Some(canon);
            }
            continue;
        }
        let ok = Command::new(&canon)
            .args(["sandbox-probe", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .is_some_and(|out| {
                if !out.status.success() {
                    return false;
                }
                serde_json::from_slice::<serde_json::Value>(&out.stdout).is_ok_and(|v| {
                    v.get("ok").and_then(serde_json::Value::as_bool) == Some(true)
                        && v.get("kernel_enforced")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                        && v.get("backend").and_then(serde_json::Value::as_str)
                            == Some("axon_lpac_job")
                })
            });
        if let Ok(mut guard) = HELPER_PROBE_CACHE.lock() {
            *guard = Some((canon.clone(), ok));
        }
        if ok {
            return Some(canon);
        }
    }
    None
}

/// Probes local OCI container runtimes (`docker` / `podman`).
#[must_use]
pub fn probe_container_runtime(config: &ManagedSandboxConfig) -> Option<String> {
    if config.disable_container_probe {
        return None;
    }
    for runtime in ["docker", "podman"] {
        let ok = Command::new(runtime)
            .args(["info", "--format", "{{.ServerVersion}}"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Some(runtime.to_string());
        }
    }
    None
}

/// Resolves the best active kernel-enforced channel according to the 4-tier routing policy.
#[must_use]
pub fn resolve_managed_channel(
    profile: SandboxProfile,
    config: &ManagedSandboxConfig,
) -> Option<ManagedChannel> {
    if profile == SandboxProfile::Off {
        return None;
    }
    if profile == SandboxProfile::ContainerStrict {
        return probe_container_runtime(config).map(|runtime| ManagedChannel::ContainerOci {
            runtime,
            image: config.container_image.clone(),
        });
    }
    if cfg!(target_os = "windows") {
        if let Some(endpoint) = probe_daemon_sandbox(config) {
            return Some(ManagedChannel::DaemonHttp { endpoint });
        }
        if let Some(helper_path) = probe_sidecar_helper(config) {
            return Some(ManagedChannel::SidecarCli { helper_path });
        }
    }
    if config.allow_container_fallback
        && let Some(runtime) = probe_container_runtime(config)
    {
        return Some(ManagedChannel::ContainerOci {
            runtime,
            image: config.container_image.clone(),
        });
    }
    None
}

/// Builds a hardened L3 OCI container [`Command`] isolating `workspace_root`.
#[must_use]
pub fn build_container_oci_command(
    runtime: &str,
    image: &str,
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> Command {
    let mut cmd = Command::new(runtime);
    cmd.args([
        "run",
        "--rm",
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
    ]);
    if matches!(
        profile,
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
    ) {
        cmd.arg("--network=none");
    }
    let mount = format!("{}:/workspace:rw", workspace_root.display());
    cmd.args([
        "--pids-limit=64",
        "--memory=1g",
        "--tmpfs",
        "/tmp:rw,noexec,nosuid",
        "-v",
        &mount,
        "-w",
        "/workspace",
        image,
        "sh",
        "-c",
        command,
    ]);
    cmd
}

/// Executes `command` inside `axon_lpac_job` via Daemon HTTP (`:4771`) or Sidecar CLI (`axon.exe`).
pub fn execute_managed_lpac_command(
    channel: &ManagedChannel,
    config: &ManagedSandboxConfig,
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
    timeout_ms: u64,
    max_output_bytes: usize,
    cancel: Option<&CancelToken>,
) -> Result<(ManagedExecResult, SandboxProbeReport), SomaError> {
    let wire_profile = match profile {
        SandboxProfile::WorkspaceStandard => "standard",
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict => "strict",
        SandboxProfile::Off => {
            return Err(SomaError::InvalidRequest(
                "managed LPAC execution is not valid for SandboxProfile::Off".to_string(),
            ));
        }
    };
    let spec = ManagedExecWireSpec {
        exec_id: Some(format!("soma-{}", Uuid::new_v4().simple())),
        workspace_root: workspace_root.to_path_buf(),
        command: command.to_string(),
        profile: wire_profile,
        limits: config.limits,
        timeout_ms: timeout_ms.clamp(100, 120_000),
        max_output_bytes: max_output_bytes.clamp(1024, 2 * 1024 * 1024),
        env_allowlist: BTreeMap::new(),
    };
    let res = match channel {
        ManagedChannel::DaemonHttp { endpoint } => {
            execute_via_daemon_http(endpoint, config, &spec, cancel)?
        }
        ManagedChannel::SidecarCli { helper_path } => {
            execute_via_sidecar_cli(helper_path, &spec, cancel)?
        }
        ManagedChannel::ContainerOci { .. } => {
            return Err(SomaError::InvalidRequest(
                "ContainerOci channel must use build_container_oci_command".to_string(),
            ));
        }
    };
    let report = SandboxProbeReport {
        requested: profile,
        active: profile,
        backend: "axon_lpac_job".to_string(),
        degraded_reason: None,
    };
    Ok((res, report))
}

fn execute_via_daemon_http(
    endpoint: &str,
    config: &ManagedSandboxConfig,
    spec: &ManagedExecWireSpec,
    cancel: Option<&CancelToken>,
) -> Result<ManagedExecResult, SomaError> {
    let (addr, host, port) = parse_loopback_addr(endpoint).ok_or_else(|| {
        SomaError::NonLoopbackBindForbidden(format!(
            "managed sandbox endpoint must be loopback HTTP: {endpoint}"
        ))
    })?;
    let token = resolve_daemon_auth_token(config, port);
    let body = serde_json::to_vec(spec)
        .map_err(|e| SomaError::Serialization(format!("serialize sandbox exec spec: {e}")))?;
    let exec_id = spec.exec_id.clone().unwrap_or_default();
    let http_timeout = Duration::from_millis(spec.timeout_ms.saturating_add(15_000));

    let cancel_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = if let Some(tok) = cancel {
        let tok_cloned = tok.clone();
        let done_cloned = std::sync::Arc::clone(&cancel_done);
        let token_cloned = token.clone();
        let host_cloned = host.clone();
        let id_cloned = exec_id.clone();
        Some(std::thread::spawn(move || {
            while !done_cloned.load(std::sync::atomic::Ordering::Acquire) {
                if tok_cloned.is_cancelled() {
                    let payload = serde_json::json!({ "exec_id": id_cloned }).to_string();
                    let _ = http_loopback_json(
                        addr,
                        &host_cloned,
                        port,
                        "POST",
                        "/api/sandbox/cancel",
                        token_cloned.as_deref(),
                        Some(payload.as_bytes()),
                        Duration::from_secs(3),
                    );
                    break;
                }
                std::thread::sleep(SIDECAR_POLL_INTERVAL);
            }
        }))
    } else {
        None
    };

    let result = http_loopback_json(
        addr,
        &host,
        port,
        "POST",
        "/api/sandbox/exec",
        token.as_deref(),
        Some(&body),
        http_timeout,
    );
    cancel_done.store(true, std::sync::atomic::Ordering::Release);
    if let Some(w) = watcher {
        let _ = w.join();
    }
    let (status, resp_body) = result?;
    if status != 200 {
        return Err(SomaError::Io(format!(
            "axon-rs /api/sandbox/exec returned HTTP {status}: {resp_body}"
        )));
    }
    serde_json::from_str::<ManagedExecResult>(&resp_body)
        .map_err(|e| SomaError::Serialization(format!("decode ManagedExecResult: {e}")))
}

fn execute_via_sidecar_cli(
    helper_path: &Path,
    spec: &ManagedExecWireSpec,
    cancel: Option<&CancelToken>,
) -> Result<ManagedExecResult, SomaError> {
    let payload = serde_json::to_vec(spec)
        .map_err(|e| SomaError::Serialization(format!("serialize sidecar spec: {e}")))?;
    let mut child = Command::new(helper_path)
        .args(["sandbox-exec", "--spec-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            SomaError::Io(format!(
                "spawn sandbox sidecar {}: {e}",
                helper_path.display()
            ))
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload);
    }

    let deadline = Instant::now() + Duration::from_millis(spec.timeout_ms.saturating_add(15_000));
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    std::thread::scope(|scope| {
        let out_t = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stdout_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });
        let err_t = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stderr_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    std::thread::sleep(SIDECAR_POLL_INTERVAL);
                }
                Err(_) => break,
            }
        }
        stdout_bytes = out_t.join().unwrap_or_default();
        stderr_bytes = err_t.join().unwrap_or_default();
    });

    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Ok(ManagedExecResult {
            ok: false,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            timed_out: false,
            cancelled: true,
            killed_by_job: true,
            acl_grant_ms: 0,
            cleanup_state: "clean".to_string(),
            backend: "axon_lpac_job".to_string(),
            limits_applied: spec.limits,
            duration_ms: 0,
        });
    }

    if stdout_bytes.is_empty() {
        return Err(SomaError::Io(format!(
            "sandbox sidecar produced empty stdout (stderr: {})",
            String::from_utf8_lossy(&stderr_bytes).trim()
        )));
    }
    if let Ok(parsed) = serde_json::from_slice::<ManagedExecResult>(&stdout_bytes) {
        return Ok(parsed);
    }
    Err(SomaError::Io(format!(
        "sandbox sidecar error: {}",
        String::from_utf8_lossy(&stdout_bytes).trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_limit_classifier_matches_structured_and_legacy_only() {
        assert!(is_daemon_acl_limit_error(&SomaError::Io(
            r#"axon-rs /api/sandbox/exec returned HTTP 400: {"ok":false,"error_kind":"validation_error","error_code":"workspace_too_large_for_acl","error":"validation error: cap hit"}"#.to_string()
        )));
        assert!(is_daemon_acl_limit_error(&SomaError::Io(
            r#"axon-rs /api/sandbox/exec returned HTTP 400: {"ok":false,"error":"validation error: workspace exceeds 20000 entries; refuse broad ACL grant"}"#.to_string()
        )));
        assert!(is_daemon_acl_limit_error(&SomaError::Io(
            "sandbox sidecar error: sandbox ACL precheck rejected directory exceeding 20000 entries".to_string()
        )));

        // Non-size security violations and unrelated errors must never degrade.
        for err in [
            SomaError::Io(
                r#"axon-rs /api/sandbox/exec returned HTTP 400: {"ok":false,"error":"validation error: workspace contains reparse point/junction escaping workspace root; refusing ACL grant"}"#.to_string(),
            ),
            SomaError::Io(
                r#"axon-rs /api/sandbox/exec returned HTTP 400: {"ok":false,"error":"validation error: UNC workspace paths are forbidden"}"#.to_string(),
            ),
            SomaError::Io("axon-rs /api/sandbox/exec returned HTTP 401: unauthorized".to_string()),
            SomaError::InvalidRequest("workspace_too_large_for_acl".to_string()),
        ] {
            assert!(
                !is_daemon_acl_limit_error(&err),
                "unexpectedly classified as ACL limit error: {err:?}"
            );
        }
    }
}
