//! Single-line UTF-8 JSON subprocess client for Governance 01 `synoe_handoff` operations.
//!
//! `capabilities` and `inbox_since` send `{op, input}` without `binding`.
//! `synoe_submit` (both `preview` and `commit`), `claim`, and `observe` ALWAYS include `binding`.
//! Preserves original `status`/`errors` diagnostics when an error response has an empty `op`.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::mcp_runtime::{apply_sanitized_env, kill_process_tree};
use crate::synoe_master::registry::LineJsonServiceConfig;
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{AdapterStatus, MasterError, RunBinding};
use crate::synoe_master::validation::{reject_unknown_fields, validate_binding_match};

const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;

/// Negotiated capability flags returned by `governance_handoff` `capabilities`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HandoffCapabilities {
    pub inbox_since_schema: Option<String>,
    pub legacy_inbox_compat: bool,
    pub phase_ref_resolution: Option<String>,
    pub observe_source_seq_min: u64,
    pub local_queue_only: bool,
    pub supported_ops: Vec<String>,
}

/// Parsed response envelope returned by `synoe_handoff`.
#[derive(Debug, Clone, PartialEq)]
pub struct HandoffResponse {
    pub op: String,
    pub status: AdapterStatus,
    pub output: Option<Value>,
    pub errors: Vec<String>,
}

/// Subprocess client for the host-trusted `governance_handoff` single-line JSON entry.
#[derive(Debug, Clone, Default)]
pub struct GovernanceHandoffClient;

impl GovernanceHandoffClient {
    /// Queries and parses handoff capabilities (`{op, input}`, no `binding`).
    pub fn capabilities(
        &self,
        cfg: &LineJsonServiceConfig,
    ) -> Result<HandoffCapabilities, MasterError> {
        let resp = self.call_raw(cfg, "capabilities", None, json!({}))?;
        if resp.status != AdapterStatus::Ok {
            return Err(MasterError::Blocked(format!(
                "governance_handoff capabilities blocked: {:?}",
                resp.errors
            )));
        }
        let out = resp.output.unwrap_or(Value::Null);
        Ok(HandoffCapabilities {
            inbox_since_schema: out
                .get("inbox_since_schema")
                .and_then(Value::as_str)
                .map(String::from),
            legacy_inbox_compat: out
                .get("legacy_inbox_compat")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            phase_ref_resolution: out
                .get("phase_ref_resolution")
                .and_then(Value::as_str)
                .map(String::from),
            observe_source_seq_min: out
                .get("observe_source_seq_min")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1),
            local_queue_only: out
                .get("local_queue_only")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            supported_ops: out
                .get("supported_ops")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// Discovery-only bounded inbox query (`{op, input}`, no `binding`, limit `1..=50`).
    pub fn inbox_since(
        &self,
        cfg: &LineJsonServiceConfig,
        after_cursor: u64,
        limit: u64,
    ) -> Result<HandoffResponse, MasterError> {
        self.call_raw(
            cfg,
            "inbox_since",
            None,
            json!({ "after_cursor": after_cursor, "limit": limit.clamp(1, 50) }),
        )
    }

    /// Controlled `synoe_submit` (`mode: "preview"` or `"commit"`, ALWAYS includes `binding`).
    pub fn synoe_submit(
        &self,
        cfg: &LineJsonServiceConfig,
        binding: &RunBinding,
        input: Value,
    ) -> Result<HandoffResponse, MasterError> {
        self.call_raw(cfg, "synoe_submit", Some(binding), input)
    }

    /// Controlled `claim` handoff (ALWAYS includes `binding`, typically `submit_run_id`).
    pub fn claim(
        &self,
        cfg: &LineJsonServiceConfig,
        binding: &RunBinding,
        input: Value,
    ) -> Result<HandoffResponse, MasterError> {
        self.call_raw(cfg, "claim", Some(binding), input)
    }

    /// Publishes minimal observation with `source_seq >= 1` (ALWAYS includes `binding`).
    pub fn observe(
        &self,
        cfg: &LineJsonServiceConfig,
        binding: &RunBinding,
        claim_ref: &str,
        event_id: &str,
        source_seq: u64,
        observation_ref: &str,
    ) -> Result<HandoffResponse, MasterError> {
        if source_seq < 1 {
            return Err(MasterError::InvalidInput(
                "handoff observe requires source_seq >= 1".into(),
            ));
        }
        self.call_raw(
            cfg,
            "observe",
            Some(binding),
            json!({
                "claim_ref": claim_ref,
                "event_id": event_id,
                "source_seq": source_seq,
                "observation_ref": observation_ref,
            }),
        )
    }

    fn call_raw(
        &self,
        cfg: &LineJsonServiceConfig,
        op: &str,
        binding: Option<&RunBinding>,
        input: Value,
    ) -> Result<HandoffResponse, MasterError> {
        let req = match binding {
            Some(b) => json!({ "op": op, "binding": b, "input": input }),
            None => json!({ "op": op, "input": input }),
        };
        let mut line =
            serde_json::to_vec(&req).map_err(|e| MasterError::Serialization(e.to_string()))?;
        line.push(b'\n');

        let mut cmd = Command::new(cfg.command.trim());
        cmd.args(&cfg.args)
            .current_dir(&cfg.work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_sanitized_env(&mut cmd, &cfg.env_keys);

        let mut child = cmd.spawn().map_err(|e| {
            MasterError::Transport(format!("spawn handoff '{}' failed: {e}", cfg.service_id))
        })?;
        let pid = child.id();
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&line).and_then(|()| stdin.flush());
        }
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let target = Arc::clone(&stderr_buf);
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 || data.len() >= MAX_STDERR_BYTES {
                        break;
                    }
                    let room = MAX_STDERR_BYTES - data.len();
                    data.extend_from_slice(&chunk[..n.min(room)]);
                }
                *target.lock().unwrap_or_else(|e| e.into_inner()) =
                    String::from_utf8_lossy(&data).trim().to_string();
            });
        }
        let (tx, rx) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut buf = String::new();
                let res = BufReader::new(stdout)
                    .take(MAX_LINE_BYTES as u64)
                    .read_line(&mut buf);
                let _ = tx.send(res.map(|_| buf));
            });
        }
        let timeout = Duration::from_millis(cfg.timeout_ms.clamp(100, 120_000));
        let raw_line = match rx.recv_timeout(timeout) {
            Ok(Ok(s)) if !s.trim().is_empty() => s,
            Ok(Ok(_)) => {
                kill_process_tree(pid);
                let _ = child.wait();
                let diag = stderr_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(MasterError::Transport(format!(
                    "handoff '{}' returned empty stdout ({diag})",
                    cfg.service_id
                )));
            }
            Ok(Err(e)) => {
                kill_process_tree(pid);
                let _ = child.wait();
                return Err(MasterError::Transport(format!(
                    "handoff '{}' stdout error: {e}",
                    cfg.service_id
                )));
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                kill_process_tree(pid);
                let _ = child.kill();
                let _ = child.wait();
                let diag = stderr_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(MasterError::Transport(format!(
                    "handoff '{}' timed out or disconnected ({diag})",
                    cfg.service_id
                )));
            }
        };
        let _ = child.wait();
        parse_handoff_response(raw_line.trim(), op, binding)
    }
}

fn parse_handoff_response(
    raw: &str,
    expected_op: &str,
    expected_binding: Option<&RunBinding>,
) -> Result<HandoffResponse, MasterError> {
    let val = parse_strict_json(raw)?;
    let obj = val.as_object().ok_or_else(|| {
        MasterError::InvalidInput("handoff response must be a JSON object".into())
    })?;
    reject_unknown_fields(
        obj,
        &["op", "binding", "status", "output", "errors"],
        "handoff_response",
    )?;
    let status_val = obj
        .get("status")
        .cloned()
        .ok_or_else(|| MasterError::InvalidInput("handoff response missing status".into()))?;
    let status: AdapterStatus = serde_json::from_value(status_val)
        .map_err(|e| MasterError::InvalidInput(format!("handoff status invalid: {e}")))?;
    let op = obj
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let output = obj.get("output").cloned().filter(|v| !v.is_null());
    let errors = obj
        .get("errors")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    // Preserve original status & errors diagnostics when error response carries empty `op`.
    if op.is_empty() && status != AdapterStatus::Ok {
        return Ok(HandoffResponse {
            op,
            status,
            output,
            errors,
        });
    }
    if op != expected_op {
        return Err(MasterError::Conflict(format!(
            "handoff op mismatch: expected '{expected_op}', got '{op}'"
        )));
    }
    if let (Some(exp), Some(b_val)) = (expected_binding, obj.get("binding"))
        && !b_val.is_null()
    {
        let incoming: RunBinding = serde_json::from_value(b_val.clone())
            .map_err(|e| MasterError::InvalidInput(format!("handoff binding echo invalid: {e}")))?;
        validate_binding_match(exp, &incoming, false)?;
        if incoming.epoch != exp.epoch {
            return Err(MasterError::Conflict(
                "handoff binding epoch echo mismatch".into(),
            ));
        }
    }
    Ok(HandoffResponse {
        op,
        status,
        output,
        errors,
    })
}
