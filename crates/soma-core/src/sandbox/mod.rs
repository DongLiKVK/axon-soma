//! OS sandbox capability probe, defense-in-depth guards, and command wrapper for Harness v3.

pub mod capability;
pub mod env;
pub mod guard;
pub mod managed;
pub mod unix;

pub use capability::*;
pub use env::*;
pub use guard::*;
pub use managed::*;
pub use unix::*;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::SomaError;

/// RAII guard that removes a temporary Windows `.cmd` script on drop.
#[derive(Debug)]
pub struct TempCommandScriptGuard {
    path: Option<PathBuf>,
}

impl TempCommandScriptGuard {
    /// Creates a guard responsible for deleting `path` when dropped.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Returns the path of the temporary script if still owned.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl Drop for TempCommandScriptGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Sandboxed [`Command`] paired with an optional RAII temporary script cleanup guard.
#[derive(Debug)]
pub struct SandboxedCommand {
    pub command: Command,
    pub cleanup_guard: Option<TempCommandScriptGuard>,
}

/// Execution isolation profile requested for workspace commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProfile {
    Off,
    #[default]
    WorkspaceStandard,
    WorkspaceStrict,
    ContainerStrict,
}

impl SandboxProfile {
    /// Parses a sandbox profile from its string representation.
    #[must_use]
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "workspace_standard" => Some(Self::WorkspaceStandard),
            "workspace_strict" => Some(Self::WorkspaceStrict),
            "container_strict" => Some(Self::ContainerStrict),
            _ => None,
        }
    }

    /// Returns the canonical `snake_case` name of this sandbox profile.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::WorkspaceStandard => "workspace_standard",
            Self::WorkspaceStrict => "workspace_strict",
            Self::ContainerStrict => "container_strict",
        }
    }
}

/// Honest capability report describing the active sandbox backend for a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProbeReport {
    pub requested: SandboxProfile,
    pub active: SandboxProfile,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

impl SandboxProbeReport {
    /// Returns `true` when the active backend enforces OS kernel-level isolation.
    #[must_use]
    pub fn is_kernel_enforced(&self) -> bool {
        self.degraded_reason.is_none()
            && matches!(
                self.backend.as_str(),
                "bubblewrap" | "macos_seatbelt" | "axon_lpac_job" | "container_oci"
            )
    }

    /// Returns the structured [`SandboxCapabilityMatrix`] matching this probe report.
    #[must_use]
    pub fn capability_matrix(&self) -> SandboxCapabilityMatrix {
        capability_matrix_for_target(
            std::env::consts::OS,
            self.active,
            &self.backend,
            self.degraded_reason.clone(),
        )
    }
}

/// Fail-closed hard gate: rejects execution when strict/container isolation is requested
/// with `fail_closed = true` and the active backend is not kernel-enforced.
pub fn enforce_fail_closed(
    profile: SandboxProfile,
    report: &SandboxProbeReport,
    fail_closed: bool,
) -> Result<(), SomaError> {
    if fail_closed
        && matches!(
            profile,
            SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
        )
        && !report.is_kernel_enforced()
    {
        let reason = report.degraded_reason.clone().unwrap_or_else(|| {
            "active sandbox backend does not enforce OS kernel isolation".to_string()
        });
        let remediation = if cfg!(target_os = "windows") {
            "Start axon-rs daemon (`axon daemon` on 127.0.0.1:4771), set SOMA_SANDBOX_HELPER=/path/to/axon.exe, or enable Docker/Podman with container_strict (or set SOMA_SANDBOX_FAIL_CLOSED=0 to allow degraded execution)"
        } else if cfg!(target_os = "linux") {
            "Install bubblewrap (`bwrap`) with unprivileged user namespaces enabled, or enable Docker/Podman with container_strict (or set SOMA_SANDBOX_FAIL_CLOSED=0 to allow degraded execution)"
        } else {
            "Enable sandbox-exec (macOS Seatbelt) or Docker/Podman with container_strict (or set SOMA_SANDBOX_FAIL_CLOSED=0 to allow degraded execution)"
        };
        return Err(SomaError::SandboxKernelRequired {
            backend: report.backend.clone(),
            reason,
            remediation: remediation.to_string(),
        });
    }
    Ok(())
}

/// Probes the host OS **and** managed LPAC+Job / L3 OCI container routes for `profile`.
#[must_use]
pub fn probe_sandbox_with_config(
    profile: SandboxProfile,
    managed: &ManagedSandboxConfig,
) -> (SandboxProbeReport, Option<ManagedChannel>) {
    if profile == SandboxProfile::Off {
        return (
            SandboxProbeReport {
                requested: profile,
                active: SandboxProfile::Off,
                backend: "none".to_string(),
                degraded_reason: None,
            },
            None,
        );
    }

    if let Some(channel) = resolve_managed_channel(profile, managed) {
        let backend = match channel {
            ManagedChannel::DaemonHttp { .. } | ManagedChannel::SidecarCli { .. } => {
                "axon_lpac_job"
            }
            ManagedChannel::ContainerOci { .. } => "container_oci",
        };
        return (
            SandboxProbeReport {
                requested: profile,
                active: profile,
                backend: backend.to_string(),
                degraded_reason: None,
            },
            Some(channel),
        );
    }

    if profile == SandboxProfile::ContainerStrict {
        return (
            SandboxProbeReport {
                requested: profile,
                active: profile,
                backend: "container_unavailable".to_string(),
                degraded_reason: Some(
                    "container_strict requested but neither docker nor podman is available and responding"
                        .to_string(),
                ),
            },
            None,
        );
    }

    (probe_sandbox(profile), None)
}

/// Builds a wrapped [`Command`] honoring managed container routing (`container_oci`) when selected.
pub fn build_sandboxed_command_with_config(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
    managed: &ManagedSandboxConfig,
) -> Result<(Command, SandboxProbeReport, Option<ManagedChannel>), SomaError> {
    let (prepared, report, channel) =
        prepare_sandboxed_command_with_config(workspace_root, command, profile, managed)?;
    Ok((prepared.command, report, channel))
}

/// Validates and builds a wrapped [`SandboxedCommand`] honoring managed container routing
/// (`container_oci`), preserving any temporary script cleanup guard until the caller finishes
/// executing the subprocess.
pub fn prepare_sandboxed_command_with_config(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
    managed: &ManagedSandboxConfig,
) -> Result<(SandboxedCommand, SandboxProbeReport, Option<ManagedChannel>), SomaError> {
    validate_command_policy(workspace_root, command, profile)?;
    let (mut report, channel) = probe_sandbox_with_config(profile, managed);
    if let Some(ManagedChannel::ContainerOci {
        ref runtime,
        ref image,
    }) = channel
    {
        let cmd = build_container_oci_command(runtime, image, workspace_root, command, profile);
        return Ok((
            SandboxedCommand {
                command: cmd,
                cleanup_guard: None,
            },
            report,
            channel,
        ));
    }
    let mut prepared =
        wrap_platform_command_prepared(workspace_root, command, profile, &mut report)?;
    apply_sandboxed_env(&mut prepared.command, profile, workspace_root);
    Ok((prepared, report, channel))
}

/// Probes the host OS for available sandbox enforcement backends for `profile`.
#[must_use]
pub fn probe_sandbox(profile: SandboxProfile) -> SandboxProbeReport {
    if profile == SandboxProfile::Off {
        return SandboxProbeReport {
            requested: profile,
            active: SandboxProfile::Off,
            backend: "none".to_string(),
            degraded_reason: None,
        };
    }

    #[cfg(target_os = "linux")]
    {
        if binary_in_path("bwrap") {
            if bwrap_is_usable() {
                SandboxProbeReport {
                    requested: profile,
                    active: profile,
                    backend: "bubblewrap".to_string(),
                    degraded_reason: None,
                }
            } else {
                SandboxProbeReport {
                    requested: profile,
                    active: profile,
                    backend: "process_confined".to_string(),
                    degraded_reason: Some(
                        "bubblewrap (bwrap) is installed but user namespaces are unavailable; falling back to env whitelist, path/command guards, and process-tree cleanup"
                            .to_string(),
                    ),
                }
            }
        } else {
            SandboxProbeReport {
                requested: profile,
                active: profile,
                backend: "process_confined".to_string(),
                degraded_reason: Some(
                    "bubblewrap (bwrap) not installed; falling back to env whitelist, path/command guards, and process-tree cleanup"
                        .to_string(),
                ),
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if binary_in_path("sandbox-exec") {
            SandboxProbeReport {
                requested: profile,
                active: profile,
                backend: "macos_seatbelt".to_string(),
                degraded_reason: None,
            }
        } else {
            SandboxProbeReport {
                requested: profile,
                active: profile,
                backend: "process_confined".to_string(),
                degraded_reason: Some(
                    "macOS sandbox-exec not installed; falling back to env whitelist, path/command guards, and process-tree cleanup"
                        .to_string(),
                ),
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        SandboxProbeReport {
            requested: profile,
            active: profile,
            backend: "windows_process_confined".to_string(),
            degraded_reason: Some(
                "Windows zero-unsafe host mode enforces strict env whitelist, workspace path/symlink/junction guard, command preflight policy, and process-tree timeout/output limits; OS kernel filesystem/network isolation is not enforced (delegate to axon-rs :4771 LPAC+Job for kernel isolation)"
                    .to_string(),
            ),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        SandboxProbeReport {
            requested: profile,
            active: profile,
            backend: "process_confined".to_string(),
            degraded_reason: Some(
                "OS kernel sandbox is not supported on this platform; falling back to env whitelist, path/command guards, and process-tree cleanup"
                    .to_string(),
            ),
        }
    }
}

/// Builds a shell [`Command`] wrapped according to `profile` and returns the corresponding
/// [`SandboxProbeReport`]. Environment variables are strictly sanitized using the allowlist.
#[must_use]
pub fn build_sandboxed_command(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> (Command, SandboxProbeReport) {
    let mut report = probe_sandbox(profile);
    let mut cmd =
        match wrap_platform_command_prepared(workspace_root, command, profile, &mut report) {
            Ok(prepared) => prepared.command,
            Err(_) => {
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::process::CommandExt;
                    let sanitized = command.trim_end_matches(['\r', '\n']);
                    let mut cmd_exe = Command::new("cmd.exe");
                    cmd_exe
                        .args(["/D", "/S", "/C"])
                        .raw_arg(format!("\"{sanitized}\""))
                        .current_dir(workspace_root);
                    cmd_exe
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let mut sh = Command::new("sh");
                    sh.args(["-c", command]).current_dir(workspace_root);
                    sh
                }
            }
        };
    apply_sandboxed_env(&mut cmd, profile, workspace_root);
    (cmd, report)
}

/// Validates `command` against sandbox preflight policy before building the wrapped [`Command`].
pub fn build_sandboxed_command_checked(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> Result<(Command, SandboxProbeReport), SomaError> {
    let (prepared, report) = prepare_sandboxed_command_checked(workspace_root, command, profile)?;
    Ok((prepared.command, report))
}

/// Validates `command` against sandbox preflight policy and builds a wrapped [`SandboxedCommand`].
pub fn prepare_sandboxed_command_checked(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> Result<(SandboxedCommand, SandboxProbeReport), SomaError> {
    validate_command_policy(workspace_root, command, profile)?;
    let mut report = probe_sandbox(profile);
    let mut prepared =
        wrap_platform_command_prepared(workspace_root, command, profile, &mut report)?;
    apply_sandboxed_env(&mut prepared.command, profile, workspace_root);
    Ok((prepared, report))
}

/// Validates `command` and builds a wrapped [`Command`] whose environment is strictly filtered
/// from `env_source` (useful for deterministic testing without `unsafe` global env mutation).
pub fn build_sandboxed_command_with_env<I, K, V>(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
    env_source: I,
) -> Result<(Command, SandboxProbeReport), SomaError>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    validate_command_policy(workspace_root, command, profile)?;
    let mut report = probe_sandbox(profile);
    let mut prepared =
        wrap_platform_command_prepared(workspace_root, command, profile, &mut report)?;
    apply_sandboxed_env_from_iter(&mut prepared.command, env_source, profile, workspace_root);
    Ok((prepared.command, report))
}

fn wrap_platform_command_prepared(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
    report: &mut SandboxProbeReport,
) -> Result<SandboxedCommand, SomaError> {
    #[cfg(target_os = "linux")]
    {
        if profile != SandboxProfile::Off && report.backend == "bubblewrap" {
            let wrapped = wrap_unix_rlimit_command(command, 64, 1024 * 1024);
            let mut bwrap = Command::new("bwrap");
            bwrap.args(build_linux_bwrap_args(workspace_root, &wrapped, profile));
            return Ok(SandboxedCommand {
                command: bwrap,
                cleanup_guard: None,
            });
        }
        let mut sh = Command::new("sh");
        sh.args(["-c", command]).current_dir(workspace_root);
        Ok(SandboxedCommand {
            command: sh,
            cleanup_guard: None,
        })
    }

    #[cfg(target_os = "macos")]
    {
        if profile != SandboxProfile::Off && report.backend == "macos_seatbelt" {
            match build_macos_seatbelt_args(workspace_root, command, profile) {
                Ok(args) => {
                    let mut sb = Command::new("sandbox-exec");
                    sb.args(args).current_dir(workspace_root);
                    return Ok(SandboxedCommand {
                        command: sb,
                        cleanup_guard: None,
                    });
                }
                Err(violation) => {
                    report.backend = "process_confined".to_string();
                    report.degraded_reason = Some(format!(
                        "failed to generate macOS Seatbelt policy ({violation}); falling back to env whitelist and process confinement"
                    ));
                }
            }
        }
        let mut sh = Command::new("sh");
        sh.args(["-c", command]).current_dir(workspace_root);
        Ok(SandboxedCommand {
            command: sh,
            cleanup_guard: None,
        })
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        let _ = (profile, report);
        let sanitized = command.trim_end_matches(['\r', '\n']);

        // 1. Single-line command: preserve W5 cmd.exe /D /S /C raw_arg quoting verbatim.
        if !sanitized.contains(['\r', '\n']) {
            let mut cmd_exe = Command::new("cmd.exe");
            cmd_exe
                .args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{sanitized}\""))
                .current_dir(workspace_root);
            return Ok(SandboxedCommand {
                command: cmd_exe,
                cleanup_guard: None,
            });
        }

        // 2. Quoted multiline inline-argument command (e.g. `python -c "a = 1\nb = 2"`):
        //    invoke executable directly so Win32 CreateProcessW passes embedded `\n` intact.
        if let Some((program, args)) = try_parse_windows_direct_multiline_argv(sanitized) {
            let mut cmd = Command::new(program);
            cmd.args(args).current_dir(workspace_root);
            return Ok(SandboxedCommand {
                command: cmd,
                cleanup_guard: None,
            });
        }

        // 3. Multiline command sequence: run via a unique temporary `.cmd` script in `%TEMP%`
        //    with an RAII drop guard to guarantee cleanup after exit/timeout/cancel.
        let script_name = format!(
            "soma_cmd_{}_{}.cmd",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let script_path = std::env::temp_dir().join(script_name);
        let mut content = String::from("@echo off\r\n");
        for line in sanitized.split('\n') {
            content.push_str(line.trim_end_matches('\r'));
            content.push_str("\r\n");
        }
        std::fs::write(&script_path, content.as_bytes()).map_err(|err| {
            SomaError::Io(format!(
                "failed to create temporary command script '{}': {err}",
                script_path.display()
            ))
        })?;
        let guard = TempCommandScriptGuard::new(script_path.clone());
        let raw_script_path = script_path.to_string_lossy();
        let clean_path = raw_script_path
            .strip_prefix(r"\\?\")
            .unwrap_or(&raw_script_path);
        let mut cmd_exe = Command::new("cmd.exe");
        cmd_exe
            .args(["/D", "/S", "/C"])
            .raw_arg(format!("\"\"{clean_path}\"\""))
            .current_dir(workspace_root);
        Ok(SandboxedCommand {
            command: cmd_exe,
            cleanup_guard: Some(guard),
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (profile, report);
        let mut sh = Command::new("sh");
        sh.args(["-c", command]).current_dir(workspace_root);
        Ok(SandboxedCommand {
            command: sh,
            cleanup_guard: None,
        })
    }
}

#[cfg(target_os = "windows")]
fn try_parse_windows_direct_multiline_argv(command: &str) -> Option<(String, Vec<String>)> {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0usize;
    let mut quote: Option<char> = None;
    let mut saw_quoted_newline = false;
    let mut in_token = false;
    let mut current = String::new();
    let mut argv = Vec::new();

    while i < chars.len() {
        let ch = chars[i];
        match quote {
            Some('"') => match ch {
                '\\' if i + 1 < chars.len() && chars[i + 1] == '"' => {
                    current.push('"');
                    i += 2;
                }
                '"' => {
                    quote = None;
                    i += 1;
                }
                '\r' => {
                    if i + 1 < chars.len() && chars[i + 1] == '\n' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    current.push('\n');
                    saw_quoted_newline = true;
                }
                '\n' => {
                    current.push('\n');
                    saw_quoted_newline = true;
                    i += 1;
                }
                other => {
                    current.push(other);
                    i += 1;
                }
            },
            Some('\'') => match ch {
                '\'' => {
                    quote = None;
                    i += 1;
                }
                '\r' => {
                    if i + 1 < chars.len() && chars[i + 1] == '\n' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    current.push('\n');
                    saw_quoted_newline = true;
                }
                '\n' => {
                    current.push('\n');
                    saw_quoted_newline = true;
                    i += 1;
                }
                other => {
                    current.push(other);
                    i += 1;
                }
            },
            Some(_) => unreachable!(),
            None => match ch {
                '\r' | '\n' | '|' | '&' | '>' | '<' | '^' | ';' | '%' | '(' | ')' | '`' => {
                    return None;
                }
                ' ' | '\t' => {
                    if in_token {
                        argv.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                    i += 1;
                }
                '"' | '\'' => {
                    quote = Some(ch);
                    in_token = true;
                    i += 1;
                }
                other => {
                    current.push(other);
                    in_token = true;
                    i += 1;
                }
            },
        }
    }

    if quote.is_some() {
        return None;
    }
    if in_token {
        argv.push(current);
    }
    if !saw_quoted_newline || argv.is_empty() {
        return None;
    }
    if !is_windows_direct_exe(&argv[0]) {
        return None;
    }
    let program = argv.remove(0);
    Some((program, argv))
}

#[cfg(target_os = "windows")]
fn is_windows_direct_exe(program: &str) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".cmd") || lower.ends_with(".bat") || lower.ends_with(".ps1") {
        return false;
    }
    let has_exe_ext = lower.ends_with(".exe") || lower.ends_with(".com");
    let candidates: Vec<String> = if has_exe_ext {
        vec![trimmed.to_string()]
    } else {
        vec![format!("{trimmed}.exe"), format!("{trimmed}.com")]
    };
    if trimmed.contains('/') || trimmed.contains('\\') {
        return candidates
            .iter()
            .any(|cand| std::fs::symlink_metadata(cand).is_ok_and(|m| !m.is_dir()));
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        for cand in &candidates {
            let full = dir.join(cand);
            if std::fs::symlink_metadata(&full).is_ok_and(|m| !m.is_dir()) {
                return true;
            }
        }
    }
    false
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn binary_in_path(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if std::fs::metadata(&candidate)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn bwrap_is_usable() -> bool {
    use std::process::Stdio;

    let ok_bin = Command::new("bwrap")
        .args(["--ro-bind", "/usr", "/usr", "--", "/bin/true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok_bin {
        return true;
    }
    Command::new("bwrap")
        .args(["--ro-bind", "/usr", "/usr", "--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_profile_parse_str_roundtrip() {
        for profile in [
            SandboxProfile::Off,
            SandboxProfile::WorkspaceStandard,
            SandboxProfile::WorkspaceStrict,
        ] {
            assert_eq!(SandboxProfile::parse_str(profile.as_str()), Some(profile));
            assert_eq!(
                SandboxProfile::parse_str(&profile.as_str().to_ascii_uppercase()),
                Some(profile)
            );
        }
        assert_eq!(
            SandboxProfile::parse_str("  workspace_strict  "),
            Some(SandboxProfile::WorkspaceStrict)
        );
        assert_eq!(SandboxProfile::parse_str("unknown"), None);
        assert_eq!(SandboxProfile::parse_str(""), None);
    }

    #[test]
    fn probe_sandbox_off_returns_none_backend() {
        let report = probe_sandbox(SandboxProfile::Off);
        assert_eq!(report.requested, SandboxProfile::Off);
        assert_eq!(report.active, SandboxProfile::Off);
        assert_eq!(report.backend, "none");
        assert_eq!(report.degraded_reason, None);
        assert!(!report.is_kernel_enforced());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn probe_sandbox_windows_reports_confined_with_degraded_reason() {
        let report = probe_sandbox(SandboxProfile::WorkspaceStandard);
        assert_eq!(report.requested, SandboxProfile::WorkspaceStandard);
        assert_eq!(report.active, SandboxProfile::WorkspaceStandard);
        assert_eq!(report.backend, "windows_process_confined");
        assert!(!report.is_kernel_enforced());
        assert!(
            report
                .degraded_reason
                .as_deref()
                .is_some_and(|reason| !reason.is_empty())
        );
    }

    #[test]
    fn build_sandboxed_command_matches_probe_report() {
        let ws = std::env::temp_dir();
        let (_cmd, report) = build_sandboxed_command(&ws, "echo hi", SandboxProfile::Off);
        assert_eq!(report, probe_sandbox(SandboxProfile::Off));
    }

    #[test]
    fn build_sandboxed_command_checked_rejects_encoded_powershell() {
        let ws = std::env::temp_dir();
        let err = build_sandboxed_command_checked(
            &ws,
            "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
            SandboxProfile::WorkspaceStandard,
        )
        .expect_err("encoded command must be blocked");
        assert!(err.to_string().contains("PowerShellEncodedCommand"));
    }
}
