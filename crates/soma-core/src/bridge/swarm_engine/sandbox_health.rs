use serde::{Deserialize, Serialize};

use super::super::SessionBridge;
use super::super::session_ops::validate_session_id;
use crate::sandbox::{
    AxonManagedSandboxRouteSpec, SandboxCapabilityMatrix, SandboxProbeReport, SandboxProfile,
    capability_matrix_for_target, probe_sandbox,
};
use crate::{AxonEngineHealth, SOMA_CORE_VERSION, SessionSummary, SomaError};

/// Availability state of the optional `axon-rs :4771` managed LPAC+Job sandbox route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedSandboxAvailability {
    NotConfigured,
    Unreachable,
    Reachable,
}

/// Honest runtime probe status for [`AxonManagedSandboxRouteSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedSandboxRouteStatus {
    pub route_spec: AxonManagedSandboxRouteSpec,
    pub availability: ManagedSandboxAvailability,
    pub endpoint_configured: bool,
    pub reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_health: Option<AxonEngineHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

/// Reference capability matrices across Linux, macOS, and Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreePlatformSandboxSummary {
    pub linux: SandboxCapabilityMatrix,
    pub macos: SandboxCapabilityMatrix,
    pub windows: SandboxCapabilityMatrix,
}

/// Combined local + three-platform + managed `:4771` sandbox health summary.
///
/// Never claims OS kernel isolation for the local host unless the host probe itself
/// enforces it (`local_kernel_enforced == true`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxHealthSummary {
    pub active_profile: SandboxProfile,
    pub host_os: String,
    pub host_probe: SandboxProbeReport,
    pub host_matrix: SandboxCapabilityMatrix,
    pub local_kernel_enforced: bool,
    #[serde(default)]
    pub fail_closed: bool,
    #[serde(default)]
    pub badge: String,
    pub platform_matrices: ThreePlatformSandboxSummary,
    pub managed_route: ManagedSandboxRouteStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_degraded_reason: Option<String>,
}

/// Aggregate bridge health snapshot including honest sandbox capability reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeHealthSnapshot {
    pub ok: bool,
    pub name: String,
    pub version: String,
    pub active_sessions: usize,
    pub engine_configured: bool,
    pub sandbox: SandboxHealthSummary,
}

/// Per-session health snapshot combining session status, approvals, evolved candidates, and sandbox state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHealthSnapshot {
    pub summary: SessionSummary,
    pub pending_approvals: usize,
    pub evolved_candidate_count: usize,
    pub sandbox: SandboxHealthSummary,
}

impl SessionBridge {
    /// Probes local OS sandbox capabilities and the optional `axon-rs :4771` managed route.
    ///
    /// Reachability of `:4771` never overrides `host_probe`, `host_matrix.backend`,
    /// `host_matrix.degraded_reason`, or `local_kernel_enforced`.
    pub async fn sandbox_health_summary(&self) -> SandboxHealthSummary {
        let profile = *self.sandbox_profile.read();
        let fail_closed = *self.sandbox_fail_closed.read();
        let managed = self.managed_sandbox.read().clone();
        let (host_probe, _) = crate::sandbox::probe_sandbox_with_config(profile, &managed);
        let local_kernel_enforced = host_probe.is_kernel_enforced();
        let badge = crate::sandbox::sandbox_badge_label(profile, &host_probe, fail_closed);
        let mut host_matrix = host_probe.capability_matrix();
        let route_spec = self.configured_managed_route_spec();
        host_matrix.managed_escalation_route = route_spec.clone();

        let managed_route = match &self.engine {
            None => ManagedSandboxRouteStatus {
                route_spec,
                availability: ManagedSandboxAvailability::NotConfigured,
                endpoint_configured: false,
                reachable: false,
                engine_health: None,
                degraded_reason: Some(
                    "axon-rs :4771 managed sandbox route is not configured".to_string(),
                ),
            },
            Some(engine) => match engine.health().await {
                Ok(health) if health.ok => ManagedSandboxRouteStatus {
                    route_spec,
                    availability: ManagedSandboxAvailability::Reachable,
                    endpoint_configured: true,
                    reachable: true,
                    engine_health: Some(health),
                    degraded_reason: None,
                },
                Ok(health) => ManagedSandboxRouteStatus {
                    route_spec,
                    availability: ManagedSandboxAvailability::Unreachable,
                    endpoint_configured: true,
                    reachable: false,
                    engine_health: Some(health),
                    degraded_reason: Some(
                        "axon-rs managed sandbox daemon responded with ok=false".to_string(),
                    ),
                },
                Err(err) => ManagedSandboxRouteStatus {
                    route_spec,
                    availability: ManagedSandboxAvailability::Unreachable,
                    endpoint_configured: true,
                    reachable: false,
                    engine_health: None,
                    degraded_reason: Some(format!(
                        "axon-rs managed sandbox daemon unreachable: {err}"
                    )),
                },
            },
        };

        let platform_matrices = build_three_platform_summary(profile, &host_matrix);
        let effective_degraded_reason = combine_degraded_reasons(
            host_matrix.degraded_reason.as_deref(),
            managed_route.degraded_reason.as_deref(),
        );

        SandboxHealthSummary {
            active_profile: profile,
            host_os: host_matrix.host_os.clone(),
            host_probe,
            host_matrix,
            local_kernel_enforced,
            fail_closed,
            badge,
            platform_matrices,
            managed_route,
            effective_degraded_reason,
        }
    }

    /// Synchronous offline sandbox summary (never probes the network or claims `Reachable`).
    #[must_use]
    pub fn sandbox_health_summary_offline(&self) -> SandboxHealthSummary {
        let profile = *self.sandbox_profile.read();
        let fail_closed = *self.sandbox_fail_closed.read();
        let host_probe = probe_sandbox(profile);
        let local_kernel_enforced = host_probe.is_kernel_enforced();
        let badge = crate::sandbox::sandbox_badge_label(profile, &host_probe, fail_closed);
        let mut host_matrix = host_probe.capability_matrix();
        let route_spec = self.configured_managed_route_spec();
        host_matrix.managed_escalation_route = route_spec.clone();

        let managed_route = if self.engine.is_some() {
            ManagedSandboxRouteStatus {
                route_spec,
                availability: ManagedSandboxAvailability::Unreachable,
                endpoint_configured: true,
                reachable: false,
                engine_health: None,
                degraded_reason: Some(
                    "offline snapshot: axon-rs managed sandbox daemon was not probed".to_string(),
                ),
            }
        } else {
            ManagedSandboxRouteStatus {
                route_spec,
                availability: ManagedSandboxAvailability::NotConfigured,
                endpoint_configured: false,
                reachable: false,
                engine_health: None,
                degraded_reason: Some(
                    "axon-rs :4771 managed sandbox route is not configured".to_string(),
                ),
            }
        };

        let platform_matrices = build_three_platform_summary(profile, &host_matrix);
        let effective_degraded_reason = combine_degraded_reasons(
            host_matrix.degraded_reason.as_deref(),
            managed_route.degraded_reason.as_deref(),
        );

        SandboxHealthSummary {
            active_profile: profile,
            host_os: host_matrix.host_os.clone(),
            host_probe,
            host_matrix,
            local_kernel_enforced,
            fail_closed,
            badge,
            platform_matrices,
            managed_route,
            effective_degraded_reason,
        }
    }

    /// Returns a live aggregate bridge health snapshot including honest sandbox status.
    pub async fn health_snapshot(&self) -> BridgeHealthSnapshot {
        BridgeHealthSnapshot {
            ok: true,
            name: "axon-soma".to_string(),
            version: SOMA_CORE_VERSION.to_string(),
            active_sessions: self.active_session_count(),
            engine_configured: self.has_engine(),
            sandbox: self.sandbox_health_summary().await,
        }
    }

    /// Returns a live per-session health snapshot including honest sandbox status.
    pub async fn session_health_snapshot(
        &self,
        session_id: &str,
    ) -> Result<SessionHealthSnapshot, SomaError> {
        validate_session_id(session_id)?;
        let (_, _) = self.ensure_loaded(session_id)?;
        let (summary, pending_approvals) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            (active.summary(), active.pending_approvals.len())
        };
        let evolved_candidate_count = self.evolver.read().candidates().len();
        let sandbox = self.sandbox_health_summary().await;
        Ok(SessionHealthSnapshot {
            summary,
            pending_approvals,
            evolved_candidate_count,
            sandbox,
        })
    }

    fn configured_managed_route_spec(&self) -> AxonManagedSandboxRouteSpec {
        let mut spec = AxonManagedSandboxRouteSpec::default();
        if let Some(eng) = &self.config.engine {
            spec.daemon_endpoint = eng.base_url.clone();
        }
        spec
    }
}

fn build_three_platform_summary(
    profile: SandboxProfile,
    host_matrix: &SandboxCapabilityMatrix,
) -> ThreePlatformSandboxSummary {
    let reference = |os: &str| -> SandboxCapabilityMatrix {
        if host_matrix.host_os == os {
            host_matrix.clone()
        } else {
            let (backend, degraded_reason) = if profile == SandboxProfile::Off {
                ("none", None)
            } else {
                match os {
                    "linux" => (
                        "bubblewrap",
                        Some(format!(
                            "non-host reference matrix (host OS is '{}'); Linux bubblewrap availability is not probed on this host",
                            host_matrix.host_os
                        )),
                    ),
                    "macos" => (
                        "macos_seatbelt",
                        Some(format!(
                            "non-host reference matrix (host OS is '{}'); macOS sandbox-exec availability is not probed on this host",
                            host_matrix.host_os
                        )),
                    ),
                    "windows" => (
                        "windows_process_confined",
                        Some(format!(
                            "non-host reference matrix (host OS is '{}'); Windows local mode is process-confined (delegate to axon-rs :4771 LPAC+Job for kernel isolation)",
                            host_matrix.host_os
                        )),
                    ),
                    _ => (
                        "process_confined",
                        Some(format!(
                            "non-host reference matrix (host OS is '{}'); not probed on this host",
                            host_matrix.host_os
                        )),
                    ),
                }
            };
            let mut matrix = capability_matrix_for_target(os, profile, backend, degraded_reason);
            matrix.managed_escalation_route = host_matrix.managed_escalation_route.clone();
            matrix
        }
    };

    ThreePlatformSandboxSummary {
        linux: reference("linux"),
        macos: reference("macos"),
        windows: reference("windows"),
    }
}

fn combine_degraded_reasons(local: Option<&str>, managed: Option<&str>) -> Option<String> {
    match (local, managed) {
        (Some(l), Some(m)) => Some(format!("{l}; managed_route: {m}")),
        (Some(l), None) => Some(l.to_string()),
        (None, Some(m)) => Some(format!("managed_route: {m}")),
        (None, None) => None,
    }
}
