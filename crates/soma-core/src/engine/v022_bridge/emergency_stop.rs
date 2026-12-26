#![forbid(unsafe_code)]

//! Safe bounded runner and fail-closed parser for `axon emergency-stop --json`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::SomaError;

use super::redact_sensitive_text;

const MAX_CLI_OUTPUT_BYTES: usize = 1024 * 1024;
const CLI_POLL_INTERVAL: Duration = Duration::from_millis(15);
const DEFAULT_EMERGENCY_STOP_TIMEOUT_MS: u64 = 5_000;

/// Target selector for `axon emergency-stop --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmergencyStopTarget {
    RunId(String),
    All,
}

/// Configuration for invoking the daemon-independent `axon emergency-stop` CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmergencyStopRequest {
    pub bin_path: PathBuf,
    pub target: EmergencyStopTarget,
    pub db_path: Option<PathBuf>,
    pub timeout_ms: u64,
}

impl Default for EmergencyStopRequest {
    fn default() -> Self {
        Self {
            bin_path: PathBuf::from("axon"),
            target: EmergencyStopTarget::All,
            db_path: None,
            timeout_ms: DEFAULT_EMERGENCY_STOP_TIMEOUT_MS,
        }
    }
}

/// Per-process-group outcome state from `axon emergency-stop --json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmergencyStopItemState {
    Stopped,
    AlreadyExited,
    StillAlive,
    Unknown,
}

/// Aggregate counts inside [`EmergencyStopReceipt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmergencyStopSummary {
    pub total: usize,
    pub stopped: usize,
    pub already_exited: usize,
    pub still_alive: usize,
    pub unknown: usize,
}

/// One entry in `results` of [`EmergencyStopReceipt`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmergencyStopItem {
    pub run_id: String,
    pub pid: u32,
    pub expected_create_time: u64,
    #[serde(default)]
    pub observed_create_time: Option<u64>,
    #[serde(default)]
    pub job_object_name: Option<String>,
    pub stopped: bool,
    pub state: EmergencyStopItemState,
    #[serde(default)]
    pub pid_reused: bool,
    #[serde(default)]
    pub active_processes_remaining: Option<u32>,
    #[serde(default)]
    pub reason: String,
}

/// Structured receipt emitted by `axon emergency-stop --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmergencyStopReceipt {
    pub ok: bool,
    pub stopped: bool,
    #[serde(default)]
    pub daemon_independent: bool,
    #[serde(default)]
    pub db_path: Option<String>,
    #[serde(default)]
    pub summary: Option<EmergencyStopSummary>,
    #[serde(default)]
    pub results: Vec<EmergencyStopItem>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Raw process output captured for [`parse_emergency_stop_output`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

/// Parses and validates `axon emergency-stop --json` output with fail-closed semantics.
pub fn parse_emergency_stop_output(
    output: &CommandOutput,
) -> Result<EmergencyStopReceipt, SomaError> {
    if output.timed_out {
        return Err(SomaError::Io("axon emergency-stop timed out".into()));
    }
    let receipt: EmergencyStopReceipt = serde_json::from_slice(&output.stdout).map_err(|e| {
        let stderr = redact_sensitive_text(&String::from_utf8_lossy(&output.stderr));
        SomaError::Serialization(format!(
            "invalid emergency-stop JSON (exit={:?}, stderr={stderr}): {e}",
            output.exit_code
        ))
    })?;
    if output.exit_code != Some(0) {
        let detail = receipt
            .error
            .as_deref()
            .map(redact_sensitive_text)
            .unwrap_or_default();
        return Err(SomaError::Io(format!(
            "axon emergency-stop failed (exit={:?}): {detail}",
            output.exit_code
        )));
    }
    if !receipt.ok || !receipt.stopped || !receipt.daemon_independent {
        return Err(SomaError::Io(format!(
            "axon emergency-stop did not confirm stop (ok={}, stopped={}, daemonIndependent={})",
            receipt.ok, receipt.stopped, receipt.daemon_independent
        )));
    }
    if let Some(s) = receipt.summary
        && (s.still_alive > 0 || s.unknown > 0)
    {
        return Err(SomaError::Io(format!(
            "axon emergency-stop left unconfirmed jobs (stillAlive={}, unknown={})",
            s.still_alive, s.unknown
        )));
    }
    Ok(receipt)
}

/// Invokes `axon emergency-stop --json` via an injected runner (for offline tests).
pub fn invoke_emergency_stop_with<F>(
    req: &EmergencyStopRequest,
    runner: F,
) -> Result<EmergencyStopReceipt, SomaError>
where
    F: FnOnce(&Path, &[String], Duration) -> Result<CommandOutput, SomaError>,
{
    if req.bin_path.as_os_str().is_empty() {
        return Err(SomaError::InvalidRequest(
            "emergency-stop bin_path must not be empty".into(),
        ));
    }
    if req.timeout_ms == 0 {
        return Err(SomaError::InvalidRequest(
            "emergency-stop timeout_ms must be > 0".into(),
        ));
    }
    let mut args = vec!["emergency-stop".to_string()];
    match &req.target {
        EmergencyStopTarget::RunId(id) => {
            let trimmed = id.trim();
            if trimmed.is_empty() {
                return Err(SomaError::InvalidRequest(
                    "emergency-stop run_id must not be empty".into(),
                ));
            }
            args.extend(["--run-id".into(), trimmed.into()]);
        }
        EmergencyStopTarget::All => args.push("--all".into()),
    }
    if let Some(db) = &req.db_path {
        args.extend(["--db".into(), db.display().to_string()]);
    }
    args.extend([
        "--timeout-ms".into(),
        req.timeout_ms.to_string(),
        "--json".into(),
    ]);
    let output = runner(&req.bin_path, &args, Duration::from_millis(req.timeout_ms))?;
    parse_emergency_stop_output(&output)
}

fn read_bounded<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(stream) = pipe {
            let _ = stream
                .take(MAX_CLI_OUTPUT_BYTES as u64)
                .read_to_end(&mut buf);
        }
        buf
    })
}

fn run_command_bounded(
    bin: &Path,
    args: &[String],
    limit: Duration,
) -> Result<CommandOutput, SomaError> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| SomaError::Io(format!("failed spawning emergency-stop CLI: {e}")))?;
    let out_h = read_bounded(child.stdout.take());
    let err_h = read_bounded(child.stderr.take());
    let deadline = Instant::now() + limit;
    let (exit_code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(st)) => break (st.code(), false),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break (None, true);
            }
            Ok(None) => thread::sleep(CLI_POLL_INTERVAL),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SomaError::Io(format!(
                    "error waiting for emergency-stop CLI: {e}"
                )));
            }
        }
    };
    Ok(CommandOutput {
        exit_code,
        stdout: out_h.join().unwrap_or_default(),
        stderr: err_h.join().unwrap_or_default(),
        timed_out,
    })
}

/// Runs `req.bin_path emergency-stop --json` with bounded timeout and output capture.
pub fn invoke_emergency_stop(
    req: &EmergencyStopRequest,
) -> Result<EmergencyStopReceipt, SomaError> {
    invoke_emergency_stop_with(req, run_command_bounded)
}
