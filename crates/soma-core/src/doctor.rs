//! Offline-safe diagnostic report generator for `soma doctor`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use axon_gateway::{GatewayClient, RetryPolicy};
use axon_protocol::PROTOCOL_VERSION;
use serde::{Deserialize, Serialize};

use crate::config::{default_user_config_path, load_effective_config};
use crate::extensions::ExtensionRegistry;
use crate::lsp::{LspStatusOverview, probe_workspace_lsp};
use crate::sandbox::{
    ManagedSandboxConfig, SandboxProbeReport, SandboxProfile, probe_sandbox_with_config,
};
use crate::skills_discovery::{
    SkillLintLimits, discover_skills, discover_workspace_instructions, lint_workspace_skills,
};
use crate::{
    AxonEngineClient, AxonEngineConfig, DEFAULT_AXON_ENGINE_URL, SOMA_CORE_VERSION, SomaError,
};

const DOCTOR_ENGINE_TIMEOUT_MS: u64 = 1_200;
const DOCTOR_GATEWAY_PROBE_TIMEOUT_MS: u64 = 5_000;

/// Options controlling `soma doctor` diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorOptions {
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub engine_url: String,
    pub no_engine: bool,
    pub probe_gateway: bool,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            data_dir: PathBuf::from(".soma"),
            engine_url: DEFAULT_AXON_ENGINE_URL.to_string(),
            no_engine: false,
            probe_gateway: false,
        }
    }
}

/// Product identity section of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorIdentity {
    pub name: String,
    pub version: String,
    pub protocol_version: String,
    pub license: String,
    pub os: String,
    pub arch: String,
}

/// OS kernel sandbox section of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorSandboxSection {
    pub profile: String,
    pub fail_closed: bool,
    pub report: SandboxProbeReport,
}

/// Gateway configuration & optional passive connectivity section of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorGatewaySection {
    pub configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_format: Option<String>,
    pub has_resolved_auth: bool,
    pub loaded_files: Vec<String>,
    pub env_overrides_applied: Vec<String>,
    pub connectivity_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connectivity_latency_ms: Option<u64>,
}

/// Redacted summary of one configured multi-model routing tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorTierSummary {
    pub tier: String,
    pub provider_id: String,
    pub model: String,
    pub has_auth_env: bool,
}

/// Multi-model routing tiers and tool loading strategy section of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorModelTiersSection {
    pub tool_loading_mode: String,
    pub routing_tiers: Vec<DoctorTierSummary>,
    pub model_tiers: BTreeMap<String, String>,
}

/// `:4771` compute pool probe section of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorEngineSection {
    pub status: String,
    pub online: bool,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_writer_idle: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_readonly_idle: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Skills, instructions, and MCP extensions health section of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorSkillsMcpSection {
    pub instruction_files: usize,
    pub discovered_skills: usize,
    pub lint_valid: bool,
    pub lint_packages_checked: usize,
    pub lint_errors: usize,
    pub lint_warnings: usize,
    pub extensions_total: usize,
    pub extensions_active: usize,
    pub mcp_servers_total: usize,
}

/// Complete diagnostic snapshot returned by [`run_doctor_report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub identity: DoctorIdentity,
    pub sandbox: DoctorSandboxSection,
    pub gateway: DoctorGatewaySection,
    pub model_tiers: DoctorModelTiersSection,
    pub lsp: LspStatusOverview,
    pub lsp_enabled: bool,
    pub engine_4771: DoctorEngineSection,
    pub skills_and_mcp: DoctorSkillsMcpSection,
}

/// Runs non-destructive, zero-paid-token diagnostics across all Axon Soma subsystems.
pub async fn run_doctor_report(opts: &DoctorOptions) -> Result<DoctorReport, SomaError> {
    let user_cfg_path = default_user_config_path();
    let global_dir = user_cfg_path.as_ref().and_then(|p| p.parent());
    let resolved = load_effective_config(Some(&opts.workspace), user_cfg_path.as_deref())?;

    let profile = SandboxProfile::parse_str(&resolved.config.sandbox_profile).unwrap_or_default();
    let mut managed = ManagedSandboxConfig::from_env();
    if let Some(ref ep) = resolved.config.sandbox_endpoint_url {
        managed.daemon_endpoint = Some(ep.clone());
    } else if !opts.no_engine {
        managed.daemon_endpoint = Some(opts.engine_url.clone());
    }
    if let Some(ref hp) = resolved.config.sandbox_helper_path {
        managed.helper_path = Some(PathBuf::from(hp));
    }
    if let Some(ref img) = resolved.config.sandbox_container_image {
        managed.container_image = img.clone();
    }
    let (sandbox_report, _) = probe_sandbox_with_config(profile, &managed);

    let (connectivity_status, connectivity_latency_ms) = if opts.probe_gateway
        && let Some(ref gw_cfg) = resolved.gateway_config
    {
        let mut probe_cfg = gw_cfg.clone();
        probe_cfg.timeout_ms = DOCTOR_GATEWAY_PROBE_TIMEOUT_MS;
        match GatewayClient::new(probe_cfg) {
            Ok(client) => {
                let api_fmt = resolved
                    .gateway_api_format
                    .map_or("openai_compat", |f| match f {
                        crate::GatewayApiFormat::OpenaiCompat => "openai_compat",
                        crate::GatewayApiFormat::AnthropicMessages => "anthropic_messages",
                        crate::GatewayApiFormat::OpenaiResponses => "openai_responses",
                        crate::GatewayApiFormat::GeminiNative => "gemini_native",
                        crate::GatewayApiFormat::AxonProtocol => "axon_protocol",
                    });
                let res = client
                    .with_retry_policy(RetryPolicy::disabled())
                    .probe_connectivity(api_fmt)
                    .await;
                let status = if res.ok {
                    "reachable".to_string()
                } else if !res.message.trim().is_empty() {
                    res.message
                } else {
                    format!("http_{}", res.status.unwrap_or(0))
                };
                (status, Some(res.latency_ms))
            }
            Err(err) => (format!("invalid_config: {err}"), None),
        }
    } else if resolved.gateway_config.is_some() {
        ("passive (pass --probe-gateway to test)".to_string(), None)
    } else {
        ("unconfigured".to_string(), None)
    };

    let mut routing_tiers = Vec::new();
    if let Some(ref rt) = resolved.config.routing_tiers {
        for (tier_name, spec) in [
            ("planner", &rt.planner),
            ("executor", &rt.executor),
            ("fast", &rt.fast),
            ("fallback", &rt.fallback),
        ] {
            if let Some(s) = spec {
                let has_auth_env = s
                    .api_key_env
                    .as_deref()
                    .is_some_and(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
                routing_tiers.push(DoctorTierSummary {
                    tier: tier_name.to_string(),
                    provider_id: s.provider_id.clone(),
                    model: s.model.clone(),
                    has_auth_env,
                });
            }
        }
    }

    let lsp_enabled = resolved.config.lsp.as_ref().is_none_or(|l| l.enabled);
    let lsp = probe_workspace_lsp(&opts.workspace, &[]);

    let engine_4771 = if opts.no_engine {
        DoctorEngineSection {
            status: "disabled".to_string(),
            online: false,
            url: opts.engine_url.clone(),
            mode: Some("standalone_mode".to_string()),
            free_writer_idle: None,
            free_readonly_idle: None,
            detail: Some("engine probing disabled via --no-engine".to_string()),
        }
    } else {
        match AxonEngineClient::new(AxonEngineConfig {
            base_url: opts.engine_url.clone(),
            mcp_token: std::env::var("AXON_MCP_TOKEN").ok(),
            timeout_ms: DOCTOR_ENGINE_TIMEOUT_MS,
        }) {
            Ok(client) => {
                let avail = client.probe_or_degrade().await;
                let (free_writer_idle, free_readonly_idle) = if avail.online {
                    (
                        Some(avail.free_writer_idle as u64),
                        Some(avail.free_readonly_idle as u64),
                    )
                } else {
                    (None, None)
                };
                DoctorEngineSection {
                    status: if avail.online {
                        "online".to_string()
                    } else {
                        "standalone_mode".to_string()
                    },
                    online: avail.online,
                    url: opts.engine_url.clone(),
                    mode: Some(format!("{:?}", avail.mode)),
                    free_writer_idle,
                    free_readonly_idle,
                    detail: avail.degraded_reason,
                }
            }
            Err(err) => DoctorEngineSection {
                status: "standalone_mode".to_string(),
                online: false,
                url: opts.engine_url.clone(),
                mode: None,
                free_writer_idle: None,
                free_readonly_idle: None,
                detail: Some(err.to_string()),
            },
        }
    };

    let instructions = discover_workspace_instructions(&opts.workspace, global_dir, 32 * 1024);
    let skills = discover_skills(&opts.workspace, global_dir);
    let lint = lint_workspace_skills(&opts.workspace, global_dir, &SkillLintLimits::default());
    let ext_dir = opts.data_dir.join("extensions");
    let (extensions_total, extensions_active, mcp_servers_total) = if ext_dir.is_dir() {
        match ExtensionRegistry::open(ext_dir) {
            Ok(reg) => {
                let ov = reg.overview();
                let active = ov
                    .extensions
                    .iter()
                    .filter(|e| e.enabled && e.health == crate::ExtensionHealth::Active)
                    .count();
                let mcp_cnt: usize = ov.extensions.iter().map(|e| e.mcp_servers_count).sum();
                (ov.extensions.len(), active, mcp_cnt)
            }
            Err(_) => (0, 0, 0),
        }
    } else {
        (0, 0, 0)
    };

    Ok(DoctorReport {
        ok: true,
        identity: DoctorIdentity {
            name: "axon-soma".to_string(),
            version: SOMA_CORE_VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION.to_string(),
            license: "LicenseRef-MITNC-1.1".to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        },
        sandbox: DoctorSandboxSection {
            profile: resolved.config.sandbox_profile,
            fail_closed: resolved.config.sandbox_fail_closed,
            report: sandbox_report,
        },
        gateway: DoctorGatewaySection {
            configured: resolved.gateway_config.is_some(),
            provider_id: resolved
                .gateway_config
                .as_ref()
                .map(|g| g.provider_id.clone()),
            endpoint_url: resolved
                .gateway_config
                .as_ref()
                .map(|g| g.endpoint_url.clone()),
            default_model: resolved
                .gateway_config
                .as_ref()
                .map(|g| g.default_model.clone()),
            api_format: resolved.gateway_api_format.map(|f| format!("{f:?}")),
            has_resolved_auth: resolved.source_report.has_resolved_auth,
            loaded_files: resolved.source_report.loaded_files,
            env_overrides_applied: resolved.source_report.env_overrides_applied,
            connectivity_status,
            connectivity_latency_ms,
        },
        model_tiers: DoctorModelTiersSection {
            tool_loading_mode: resolved.config.tool_loading_mode.as_str().to_string(),
            routing_tiers,
            model_tiers: resolved.config.model_tiers,
        },
        lsp,
        lsp_enabled,
        engine_4771,
        skills_and_mcp: DoctorSkillsMcpSection {
            instruction_files: instructions.entries.len(),
            discovered_skills: skills.len(),
            lint_valid: lint.valid,
            lint_packages_checked: lint.packages_checked,
            lint_errors: lint.error_count(),
            lint_warnings: lint.warning_count(),
            extensions_total,
            extensions_active,
            mcp_servers_total,
        },
    })
}

/// Renders a readable terminal summary for `soma doctor`.
#[must_use]
pub fn format_doctor_report_text(report: &DoctorReport) -> String {
    let mut lines = vec![
        format!(
            "Axon Soma Doctor v{} (protocol {}, {}, {}/{})",
            report.identity.version,
            report.identity.protocol_version,
            report.identity.license,
            report.identity.os,
            report.identity.arch
        ),
        format!(
            "Sandbox:   backend={} profile={} fail_closed={}{}",
            report.sandbox.report.backend,
            report.sandbox.profile,
            report.sandbox.fail_closed,
            report
                .sandbox
                .report
                .degraded_reason
                .as_deref()
                .map(|r| format!(" (degraded: {r})"))
                .unwrap_or_default()
        ),
        format!(
            "Gateway:   configured={} provider={} model={} auth={} connectivity={}",
            report.gateway.configured,
            report.gateway.provider_id.as_deref().unwrap_or("-"),
            report.gateway.default_model.as_deref().unwrap_or("-"),
            report.gateway.has_resolved_auth,
            report.gateway.connectivity_status,
        ),
        format!(
            "Tools:     loading_mode={} routing_tiers={}",
            report.model_tiers.tool_loading_mode,
            if report.model_tiers.routing_tiers.is_empty() {
                "(none)".to_string()
            } else {
                report
                    .model_tiers
                    .routing_tiers
                    .iter()
                    .map(|t| format!("{}={}", t.tier, t.model))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
        format!(
            "LSP:       enabled={} languages={} servers={}",
            report.lsp_enabled,
            if report.lsp.detected_languages.is_empty() {
                "(none)".to_string()
            } else {
                report.lsp.detected_languages.join(",")
            },
            if report.lsp.servers.is_empty() {
                "(none)".to_string()
            } else {
                report
                    .lsp
                    .servers
                    .iter()
                    .map(|s| format!("{}:{}", s.binary, s.status))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
        format!(
            "Pool 4771: status={} url={}{}",
            report.engine_4771.status,
            report.engine_4771.url,
            report
                .engine_4771
                .free_writer_idle
                .map(|w| format!(
                    " free_writer_idle={w} free_readonly_idle={}",
                    report.engine_4771.free_readonly_idle.unwrap_or(0)
                ))
                .unwrap_or_default()
        ),
        format!(
            "Skills/MCP: instructions={} skills={} lint_valid={} (err={} warn={}) extensions={}/{} mcp_servers={}",
            report.skills_and_mcp.instruction_files,
            report.skills_and_mcp.discovered_skills,
            report.skills_and_mcp.lint_valid,
            report.skills_and_mcp.lint_errors,
            report.skills_and_mcp.lint_warnings,
            report.skills_and_mcp.extensions_active,
            report.skills_and_mcp.extensions_total,
            report.skills_and_mcp.mcp_servers_total,
        ),
    ];
    if !report.gateway.loaded_files.is_empty() {
        lines.push(format!(
            "Config:    loaded={}",
            report.gateway.loaded_files.join(", ")
        ));
    }
    lines.join("\n")
}
