use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use uuid::Uuid;

use crate::{ActiveMcpExtensionSpec, ExtensionMcpServerV1};

use super::handshake::start_extension_servers;
use super::process::terminate_extension_servers;
use super::types::{
    ExtensionRestartRecord, McpRestartPolicy, McpRestartStatus, McpRuntimeState,
    RunningMcpExtension,
};

/// Out-of-process manager for `mcp.stdio.v1` extension servers bound to `ExtensionScope`.
#[derive(Debug, Default)]
pub struct McpRuntime {
    pub(super) state: RwLock<McpRuntimeState>,
}

impl Drop for McpRuntime {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

impl McpRuntime {
    /// Creates an empty [`McpRuntime`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty [`McpRuntime`] with an explicit crash restart backoff policy.
    #[must_use]
    pub fn with_restart_policy(policy: McpRestartPolicy) -> Self {
        Self {
            state: RwLock::new(McpRuntimeState {
                restart_policy: policy,
                ..McpRuntimeState::default()
            }),
        }
    }

    /// Updates the crash restart backoff and circuit-breaker policy.
    pub fn set_restart_policy(&self, policy: McpRestartPolicy) {
        self.state.write().restart_policy = policy;
    }

    /// Returns the current crash/backoff status for `ext_id`, if any crash has been recorded.
    #[must_use]
    pub fn restart_status(&self, ext_id: &str) -> Option<McpRestartStatus> {
        let state = self.state.read();
        let rec = state.restart_states.get(ext_id)?;
        Some(rec.to_status(ext_id, &state.restart_policy))
    }

    /// Resets crash count and backoff state for `ext_id`.
    pub fn reset_restart_backoff(&self, ext_id: &str) {
        self.state.write().restart_states.remove(ext_id);
    }

    /// Returns `Ok(())` if `ext_id` is eligible for automatic restart right now, or an error
    /// explaining the remaining backoff window or open circuit breaker.
    pub fn can_restart_now(&self, ext_id: &str) -> Result<(), String> {
        let state = self.state.read();
        let Some(rec) = state.restart_states.get(ext_id) else {
            return Ok(());
        };
        if let Some(last) = rec.last_crash_at
            && last.elapsed() >= Duration::from_millis(state.restart_policy.reset_window_ms)
        {
            return Ok(());
        }
        let status = rec.to_status(ext_id, &state.restart_policy);
        if status.exhausted {
            let last = status
                .last_diagnostic
                .as_deref()
                .unwrap_or("unknown failure");
            return Err(format!(
                "MCP extension '{ext_id}' restart circuit breaker open ({}/{} crashes; last: {last})",
                status.crash_count, status.max_restarts
            ));
        }
        if status.next_retry_after_ms > 0 {
            return Err(format!(
                "MCP extension '{ext_id}' is in restart backoff for {}ms (crash {}/{})",
                status.next_retry_after_ms, status.crash_count, status.max_restarts
            ));
        }
        Ok(())
    }

    /// Starts and registers a single MCP extension directly (recording its spec for restarts).
    pub fn start_extension(
        &self,
        ext_id: &str,
        scope_id: Uuid,
        source_dir: &Path,
        servers: Vec<ExtensionMcpServerV1>,
        http_servers: Vec<crate::McpHttpConfig>,
    ) -> Result<(), String> {
        let spec = ActiveMcpExtensionSpec {
            extension_id: ext_id.to_string(),
            scope_id,
            source_dir: source_dir.to_path_buf(),
            servers,
            http_servers,
        };
        let previous = {
            let mut state = self.state.write();
            state
                .last_specs
                .insert(spec.extension_id.clone(), spec.clone());
            if let Some(old) = state.extensions.remove(ext_id) {
                for tool in &old.tools {
                    state.tools.remove(&tool.entry.name);
                }
                Some(old)
            } else {
                None
            }
        };
        if let Some(old) = previous {
            terminate_extension_servers(old);
        }

        match start_extension_servers(&spec) {
            Ok(running) => {
                let mut state = self.state.write();
                let conflict = running.tools.iter().find_map(|tool| {
                    state
                        .tools
                        .contains_key(&tool.entry.name)
                        .then(|| tool.entry.name.clone())
                });
                if let Some(conflict_name) = conflict {
                    drop(state);
                    terminate_extension_servers(running);
                    let diag = format!("MCP tool name conflict: '{conflict_name}'");
                    self.record_crash(ext_id, &diag);
                    return Err(diag);
                }
                for tool in &running.tools {
                    state.tools.insert(tool.entry.name.clone(), tool.clone());
                }
                state.extensions.insert(ext_id.to_string(), running);
                state.restart_states.remove(ext_id);
                Ok(())
            }
            Err(diag) => {
                self.record_crash(ext_id, &diag);
                Err(diag)
            }
        }
    }

    /// Attempts to restart a crashed or stopped extension using its last known spec while
    /// enforcing exponential backoff and the circuit-breaker crash ceiling.
    pub fn try_restart_extension(&self, ext_id: &str) -> Result<McpRestartStatus, String> {
        self.can_restart_now(ext_id)?;
        let spec = {
            let state = self.state.read();
            state
                .last_specs
                .get(ext_id)
                .cloned()
                .ok_or_else(|| format!("no recorded MCP spec for extension '{ext_id}'"))?
        };
        let mut refreshed = spec;
        refreshed.scope_id = Uuid::new_v4();

        match start_extension_servers(&refreshed) {
            Ok(running) => {
                let mut state = self.state.write();
                let conflict = running.tools.iter().find_map(|tool| {
                    state
                        .tools
                        .contains_key(&tool.entry.name)
                        .then(|| tool.entry.name.clone())
                });
                if let Some(conflict_name) = conflict {
                    drop(state);
                    terminate_extension_servers(running);
                    let diag = format!("MCP tool name conflict: '{conflict_name}'");
                    self.record_crash(ext_id, &diag);
                    return Err(diag);
                }
                for tool in &running.tools {
                    state.tools.insert(tool.entry.name.clone(), tool.clone());
                }
                state.last_specs.insert(ext_id.to_string(), refreshed);
                state.extensions.insert(ext_id.to_string(), running);
                state.restart_states.remove(ext_id);
                Ok(McpRestartStatus {
                    extension_id: ext_id.to_string(),
                    crash_count: 0,
                    max_restarts: state.restart_policy.max_restarts,
                    backoff_ms: 0,
                    next_retry_after_ms: 0,
                    exhausted: false,
                    last_diagnostic: None,
                })
            }
            Err(diag) => {
                let status = self.record_crash(ext_id, &diag);
                Err(format!(
                    "MCP extension '{ext_id}' restart failed (crash {}/{}, backoff {}ms): {diag}",
                    status.crash_count, status.max_restarts, status.backoff_ms
                ))
            }
        }
    }

    /// Scans live stdio subprocesses, reaps any that have exited unexpectedly (preventing zombies),
    /// removes their owning extensions' registered tools, and records crash backoff counters.
    ///
    /// Returns `(extension_id, server_name, pid)` tuples for each reaped dead process.
    pub fn reap_dead_processes(&self) -> Vec<(String, String, u32)> {
        let mut reaped = Vec::new();
        let mut dead_exts: Vec<(String, String)> = Vec::new();
        let mut removed_exts = Vec::new();

        {
            let mut state = self.state.write();
            for (ext_id, running) in &state.extensions {
                for (srv_name, proc_arc) in &running.servers {
                    let mut proc = proc_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(exit_diag) = proc.poll_exited() {
                        let pid = proc.pid;
                        reaped.push((ext_id.clone(), srv_name.clone(), pid));
                        dead_exts.push((
                            ext_id.clone(),
                            format!(
                                "server '{srv_name}' (pid {pid}) exited unexpectedly: {exit_diag}"
                            ),
                        ));
                    }
                }
            }

            let mut seen_dead = HashSet::new();
            for (ext_id, diag) in dead_exts {
                if seen_dead.insert(ext_id.clone())
                    && let Some(ext) = state.extensions.remove(&ext_id)
                {
                    for tool in &ext.tools {
                        state.tools.remove(&tool.entry.name);
                    }
                    removed_exts.push(ext);
                    record_crash_locked(&mut state, &ext_id, &diag);
                }
            }
        }

        for ext in removed_exts {
            terminate_extension_servers(ext);
        }

        reaped
    }

    pub(super) fn record_crash(&self, ext_id: &str, diagnostic: &str) -> McpRestartStatus {
        let mut state = self.state.write();
        record_crash_locked(&mut state, ext_id, diagnostic)
    }

    /// Terminates and removes all MCP subprocesses and tools owned by `ext_id`.
    pub fn shutdown_extension(&self, ext_id: &str) {
        let removed = {
            let mut state = self.state.write();
            let Some(ext) = state.extensions.remove(ext_id) else {
                return;
            };
            for tool in &ext.tools {
                state.tools.remove(&tool.entry.name);
            }
            ext
        };
        terminate_extension_servers(removed);
    }

    /// Terminates every running MCP subprocess across all extensions.
    pub fn shutdown_all(&self) {
        let removed: Vec<RunningMcpExtension> = {
            let mut state = self.state.write();
            state.tools.clear();
            state.last_specs.clear();
            std::mem::take(&mut state.extensions)
                .into_values()
                .collect()
        };
        for ext in removed {
            terminate_extension_servers(ext);
        }
    }

    /// Returns active OS PIDs owned by `ext_id` (useful for lifecycle/teardown verification).
    #[must_use]
    pub fn extension_pids(&self, ext_id: &str) -> Vec<u32> {
        let state = self.state.read();
        let Some(ext) = state.extensions.get(ext_id) else {
            return Vec::new();
        };
        ext.servers
            .values()
            .map(|srv| srv.lock().unwrap_or_else(|e| e.into_inner()).pid)
            .collect()
    }
}

fn record_crash_locked(
    state: &mut McpRuntimeState,
    ext_id: &str,
    diagnostic: &str,
) -> McpRestartStatus {
    let policy = state.restart_policy.clone();
    let rec = state
        .restart_states
        .entry(ext_id.to_string())
        .or_insert(ExtensionRestartRecord {
            crash_count: 0,
            last_crash_at: None,
            last_diagnostic: None,
        });
    if let Some(last) = rec.last_crash_at
        && last.elapsed() >= Duration::from_millis(policy.reset_window_ms)
    {
        rec.crash_count = 0;
    }
    rec.crash_count = rec.crash_count.saturating_add(1);
    rec.last_crash_at = Some(Instant::now());
    rec.last_diagnostic = Some(diagnostic.to_string());
    rec.to_status(ext_id, &policy)
}
