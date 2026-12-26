//! Structured sandbox capability matrix separating local zero-unsafe guards from the
//! `axon-rs :4771` LPAC+Job managed execution route.

use serde::{Deserialize, Serialize};

use crate::process_manager::MAX_BG_LOG_BUFFER_BYTES;
use crate::sandbox::{SandboxProfile, probe_sandbox};

/// Enforcement strength of a single sandbox security control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementLevel {
    KernelEnforced,
    UserspaceGuard,
    NotEnforced,
}

/// Execution route carrying out a sandboxed command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxExecutionRoute {
    LocalZeroUnsafe,
    AxonManagedLpacJob,
    ContainerOci,
}

/// Individual security control entry in a [`SandboxCapabilityMatrix`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxControlCapability {
    pub control: String,
    pub level: EnforcementLevel,
    pub mechanism: String,
}

/// Pure metadata describing the managed `axon-rs :4771` LPAC+Job escalation route.
///
/// This type is consumed by future `bridge.rs` wiring without coupling `sandbox` to `bridge.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxonManagedSandboxRouteSpec {
    pub daemon_endpoint: String,
    pub windows_isolation_mode: String,
    pub recommended_for_profiles: Vec<SandboxProfile>,
    pub requires_unsafe_in_soma_core: bool,
    pub notes: String,
}

impl Default for AxonManagedSandboxRouteSpec {
    fn default() -> Self {
        Self {
            daemon_endpoint: "http://127.0.0.1:4771".to_string(),
            windows_isolation_mode: "LPAC + AppContainer + Job Object".to_string(),
            recommended_for_profiles: vec![
                SandboxProfile::WorkspaceStandard,
                SandboxProfile::WorkspaceStrict,
            ],
            requires_unsafe_in_soma_core: false,
            notes: "Delegates OS kernel filesystem, network, and Job Object containment to the local axon-rs :4771 daemon while keeping soma-core strictly #![forbid(unsafe_code)].".to_string(),
        }
    }
}

/// Honest, structured capability matrix describing enforced controls and residual boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCapabilityMatrix {
    pub host_os: String,
    pub profile: SandboxProfile,
    pub active_route: SandboxExecutionRoute,
    pub backend: String,
    pub kernel_filesystem_isolation: EnforcementLevel,
    pub kernel_network_isolation: EnforcementLevel,
    pub kernel_process_isolation: EnforcementLevel,
    pub env_whitelist_sanitization: EnforcementLevel,
    pub path_symlink_junction_guard: EnforcementLevel,
    pub command_preflight_guard: EnforcementLevel,
    pub process_tree_timeout_cleanup: EnforcementLevel,
    pub output_ring_buffer_cap_bytes: usize,
    pub controls: Vec<SandboxControlCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    pub managed_escalation_route: AxonManagedSandboxRouteSpec,
}

/// Builds a [`SandboxCapabilityMatrix`] for the given target OS, profile, and active backend.
#[must_use]
pub fn capability_matrix_for_target(
    host_os: &str,
    profile: SandboxProfile,
    backend: &str,
    degraded_reason: Option<String>,
) -> SandboxCapabilityMatrix {
    let is_off = profile == SandboxProfile::Off;
    let is_strict = matches!(
        profile,
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
    );

    let (kernel_fs, kernel_net, kernel_proc) = if is_off {
        (
            EnforcementLevel::NotEnforced,
            EnforcementLevel::NotEnforced,
            EnforcementLevel::NotEnforced,
        )
    } else {
        match backend {
            "bubblewrap" => (
                EnforcementLevel::KernelEnforced,
                if is_strict {
                    EnforcementLevel::KernelEnforced
                } else {
                    EnforcementLevel::NotEnforced
                },
                EnforcementLevel::KernelEnforced,
            ),
            "macos_seatbelt" => (
                EnforcementLevel::KernelEnforced,
                if is_strict {
                    EnforcementLevel::KernelEnforced
                } else {
                    EnforcementLevel::NotEnforced
                },
                EnforcementLevel::KernelEnforced,
            ),
            "axon_lpac_job" => (
                EnforcementLevel::KernelEnforced,
                if is_strict {
                    EnforcementLevel::KernelEnforced
                } else {
                    EnforcementLevel::UserspaceGuard
                },
                EnforcementLevel::KernelEnforced,
            ),
            "container_oci" => (
                EnforcementLevel::KernelEnforced,
                if is_strict {
                    EnforcementLevel::KernelEnforced
                } else {
                    EnforcementLevel::NotEnforced
                },
                EnforcementLevel::KernelEnforced,
            ),
            _ => (
                EnforcementLevel::NotEnforced,
                EnforcementLevel::NotEnforced,
                EnforcementLevel::NotEnforced,
            ),
        }
    };

    let active_route = match backend {
        "axon_lpac_job" => SandboxExecutionRoute::AxonManagedLpacJob,
        "container_oci" => SandboxExecutionRoute::ContainerOci,
        _ => SandboxExecutionRoute::LocalZeroUnsafe,
    };

    let env_level = EnforcementLevel::UserspaceGuard;
    let path_level = if is_off {
        EnforcementLevel::NotEnforced
    } else {
        EnforcementLevel::UserspaceGuard
    };
    let cmd_level = if is_off {
        EnforcementLevel::NotEnforced
    } else {
        EnforcementLevel::UserspaceGuard
    };
    let proc_cleanup_level = EnforcementLevel::UserspaceGuard;

    let controls = vec![
        SandboxControlCapability {
            control: "kernel_filesystem_isolation".to_string(),
            level: kernel_fs,
            mechanism: match backend {
                "bubblewrap" => "Linux mount namespace (--ro-bind minimal + --bind workspace)",
                "macos_seatbelt" => "macOS Seatbelt SBPL (deny default + workspace subpath)",
                "axon_lpac_job" => "axon-rs :4771 LPAC/AppContainer ACL",
                "container_oci" => "OCI container (--read-only --cap-drop=ALL + workspace bind)",
                _ => "none (local zero-unsafe host mode)",
            }
            .to_string(),
        },
        SandboxControlCapability {
            control: "kernel_network_isolation".to_string(),
            level: kernel_net,
            mechanism: match (backend, is_strict) {
                ("bubblewrap", true) => "Linux network namespace (--unshare-net)",
                ("macos_seatbelt", true) => "macOS Seatbelt (deny network*)",
                ("axon_lpac_job", true) => "axon-rs :4771 LPAC network capability deny",
                ("container_oci", true) => "OCI container --network=none",
                _ => "not kernel-enforced for this profile/backend",
            }
            .to_string(),
        },
        SandboxControlCapability {
            control: "kernel_process_isolation".to_string(),
            level: kernel_proc,
            mechanism: match backend {
                "bubblewrap" => "Linux PID/IPC/UTS namespaces + --die-with-parent",
                "macos_seatbelt" => "macOS Seatbelt process/signal confinement",
                "axon_lpac_job" => "axon-rs :4771 Windows Job Object containment",
                "container_oci" => "OCI container (--pids-limit=64 --memory=1g --security-opt=no-new-privileges)",
                _ => "none (local zero-unsafe host mode)",
            }
            .to_string(),
        },
        SandboxControlCapability {
            control: "env_whitelist_sanitization".to_string(),
            level: env_level,
            mechanism: "env_clear() + strict profile allowlist + sensitive key denylist"
                .to_string(),
        },
        SandboxControlCapability {
            control: "path_symlink_junction_guard".to_string(),
            level: path_level,
            mechanism: "canonicalize walk + reparse-point/symlink escape + ADS/DOS device checks"
                .to_string(),
        },
        SandboxControlCapability {
            control: "command_preflight_guard".to_string(),
            level: cmd_level,
            mechanism: "PowerShell encoded/cradle block + dangerous path/credential/traversal checks"
                .to_string(),
        },
        SandboxControlCapability {
            control: "process_tree_timeout_cleanup".to_string(),
            level: proc_cleanup_level,
            mechanism: "watchdog condvar timeout + recursive tree kill (taskkill /T /F or Unix pgrep/kill) + Drop cleanup".to_string(),
        },
    ];

    SandboxCapabilityMatrix {
        host_os: host_os.to_string(),
        profile,
        active_route,
        backend: backend.to_string(),
        kernel_filesystem_isolation: kernel_fs,
        kernel_network_isolation: kernel_net,
        kernel_process_isolation: kernel_proc,
        env_whitelist_sanitization: env_level,
        path_symlink_junction_guard: path_level,
        command_preflight_guard: cmd_level,
        process_tree_timeout_cleanup: proc_cleanup_level,
        output_ring_buffer_cap_bytes: MAX_BG_LOG_BUFFER_BYTES,
        controls,
        degraded_reason,
        managed_escalation_route: AxonManagedSandboxRouteSpec::default(),
    }
}

/// Probes the current host OS and returns its full [`SandboxCapabilityMatrix`].
#[must_use]
pub fn probe_capability_matrix(profile: SandboxProfile) -> SandboxCapabilityMatrix {
    let report = probe_sandbox(profile);
    capability_matrix_for_target(
        std::env::consts::OS,
        profile,
        &report.backend,
        report.degraded_reason,
    )
}

/// Returns the target capability matrix representing kernel-enforced delegation to
/// `axon-rs :4771` LPAC+Job on Windows.
#[must_use]
pub fn axon_managed_lpac_job_matrix(profile: SandboxProfile) -> SandboxCapabilityMatrix {
    capability_matrix_for_target("windows", profile, "axon_lpac_job", None)
}

/// Human-readable enforcement badge label shared across bridge health, TUI, and Desktop.
#[must_use]
pub fn sandbox_badge_label(
    profile: SandboxProfile,
    report: &crate::sandbox::SandboxProbeReport,
    fail_closed: bool,
) -> String {
    if profile == SandboxProfile::Off {
        return "SANDBOX OFF".to_string();
    }
    if report.is_kernel_enforced() {
        return match report.backend.as_str() {
            "axon_lpac_job" => "KERNEL ENFORCED (LPAC+Job)".to_string(),
            "bubblewrap" => "KERNEL ENFORCED (bwrap)".to_string(),
            "macos_seatbelt" => "KERNEL ENFORCED (Seatbelt)".to_string(),
            "container_oci" => "CONTAINER (OCI)".to_string(),
            other => format!("KERNEL ENFORCED ({other})"),
        };
    }
    if fail_closed
        && matches!(
            profile,
            SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
        )
    {
        return "FAIL-CLOSED".to_string();
    }
    "DEGRADED (Userspace)".to_string()
}
