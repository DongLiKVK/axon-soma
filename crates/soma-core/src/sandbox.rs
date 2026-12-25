//! OS sandbox capability probe and command wrapper for Harness v3.

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

/// Execution isolation profile requested for workspace commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProfile {
    Off,
    #[default]
    WorkspaceStandard,
    WorkspaceStrict,
}

impl SandboxProfile {
    /// Parses a sandbox profile from its string representation.
    #[must_use]
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "workspace_standard" => Some(Self::WorkspaceStandard),
            "workspace_strict" => Some(Self::WorkspaceStrict),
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
                    "bubblewrap (bwrap) not installed; falling back to working-dir and env sanitization"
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
                backend: "process_confined".to_string(),
                degraded_reason: Some(
                    "macOS sandbox-exec is present but not enforced by this backend; falling back to working-dir and env sanitization"
                        .to_string(),
                ),
            }
        } else {
            SandboxProbeReport {
                requested: profile,
                active: profile,
                backend: "process_confined".to_string(),
                degraded_reason: Some(
                    "macOS sandbox-exec not installed; falling back to working-dir and env sanitization"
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
                "Windows uses working-directory confinement, sanitized environment, and process-tree termination; kernel filesystem/network isolation is not enforced"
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
                "OS kernel sandbox is not supported on this platform; falling back to working-dir and env sanitization"
                    .to_string(),
            ),
        }
    }
}

/// Builds a shell [`Command`] wrapped according to `profile` and returns the corresponding
/// [`SandboxProbeReport`]. Sensitive environment variables are always stripped.
#[must_use]
pub fn build_sandboxed_command(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> (Command, SandboxProbeReport) {
    let report = probe_sandbox(profile);

    #[cfg(target_os = "linux")]
    let mut cmd = if profile != SandboxProfile::Off && report.backend == "bubblewrap" {
        let mut bwrap = Command::new("bwrap");
        bwrap
            .arg("--ro-bind")
            .arg("/")
            .arg("/")
            .arg("--bind")
            .arg(workspace_root)
            .arg(workspace_root)
            .arg("--dev")
            .arg("/dev")
            .arg("--proc")
            .arg("/proc");
        if profile == SandboxProfile::WorkspaceStrict {
            bwrap.arg("--unshare-net");
        }
        bwrap
            .arg("--chdir")
            .arg(workspace_root)
            .arg("--")
            .arg("sh")
            .arg("-c")
            .arg(command);
        bwrap
    } else {
        let mut sh = Command::new("sh");
        sh.args(["-c", command]).current_dir(workspace_root);
        sh
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut cmd_exe = Command::new("cmd");
        cmd_exe.args(["/C", command]).current_dir(workspace_root);
        cmd_exe
    };

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let mut cmd = {
        let mut sh = Command::new("sh");
        sh.args(["-c", command]).current_dir(workspace_root);
        sh
    };

    crate::mcp_runtime::apply_workspace_command_sanitized_env(&mut cmd);
    (cmd, report)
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
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn probe_sandbox_windows_reports_confined_with_degraded_reason() {
        let report = probe_sandbox(SandboxProfile::WorkspaceStandard);
        assert_eq!(report.requested, SandboxProfile::WorkspaceStandard);
        assert_eq!(report.active, SandboxProfile::WorkspaceStandard);
        assert_eq!(report.backend, "windows_process_confined");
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
}
