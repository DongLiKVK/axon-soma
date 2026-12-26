//! Layered configuration persistence and environment key auto-detection for Harness v3.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use axon_gateway::{
    GatewayConfig, ModelTier, ModelTierRouter, ProviderAuth, RouteTarget, TierConfig, WireProtocol,
};
use axon_ops_adapter::PermissionMode;
use axon_protocol::UsageProvenance;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{GatewayApiFormat, MAX_ALLOWED_AUTO_TOOL_ROUNDS, SomaError};

/// Current schema version for persisted Soma configuration files.
pub const SOMA_CONFIG_VERSION: u32 = 1;

/// Default sandbox profile applied when no layer specifies one.
pub const DEFAULT_SANDBOX_PROFILE: &str = "workspace_standard";

/// Default gateway request timeout in milliseconds.
pub const DEFAULT_GATEWAY_TIMEOUT_MS: u64 = 60_000;

/// Default maximum auto-recalled verified memory hits injected per turn.
pub const DEFAULT_AUTO_MEMORY_MAX_HITS: usize = 4;

/// Default maximum total bytes of auto-recalled verified memory injected per turn.
pub const DEFAULT_AUTO_MEMORY_MAX_BYTES: usize = 2_048;

fn default_config_version() -> u32 {
    SOMA_CONFIG_VERSION
}

fn default_sandbox_profile() -> String {
    DEFAULT_SANDBOX_PROFILE.to_string()
}

fn default_sandbox_fail_closed() -> bool {
    true
}

fn default_true() -> bool {
    true
}

fn default_auto_memory_recall() -> bool {
    true
}

fn default_auto_memory_max_hits() -> usize {
    DEFAULT_AUTO_MEMORY_MAX_HITS
}

fn default_auto_memory_max_bytes() -> usize {
    DEFAULT_AUTO_MEMORY_MAX_BYTES
}

/// Finite, non-negative USD cost limit wrapper that preserves `Eq` via IEEE 754 bit equality.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UsdLimit(pub f64);

impl PartialEq for UsdLimit {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for UsdLimit {}

impl UsdLimit {
    /// Validates that the USD limit is finite and non-negative.
    pub fn validate(&self) -> Result<(), SomaError> {
        if !self.0.is_finite() || self.0 < 0.0 {
            return Err(SomaError::InvalidRequest(format!(
                "hard_cost_usd_limit must be finite and non-negative, got {}",
                self.0
            )));
        }
        Ok(())
    }

    /// Returns the raw USD float value.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

/// Persisted route target specification for one tier in [`RoutingTiersConfigV1`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierRouteSpecV1 {
    pub provider_id: String,
    pub endpoint_url: String,
    pub model: String,
    #[serde(default)]
    pub api_format: GatewayApiFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_provenance: Option<UsageProvenance>,
}

/// Multi-model tiered routing configuration mapping task roles to endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingTiersConfigV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner: Option<TierRouteSpecV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<TierRouteSpecV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<TierRouteSpecV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<TierRouteSpecV1>,
}

impl RoutingTiersConfigV1 {
    /// Validates `api_key_env` on every configured tier to prevent raw secret persistence.
    pub fn validate_env_names(&self) -> Result<(), SomaError> {
        for spec in [&self.planner, &self.executor, &self.fast, &self.fallback]
            .into_iter()
            .flatten()
        {
            if let Some(ref env_name) = spec.api_key_env {
                validate_api_key_env_name(env_name)?;
            }
        }
        Ok(())
    }

    /// Returns `true` when no routing tiers are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.planner.is_none()
            && self.executor.is_none()
            && self.fast.is_none()
            && self.fallback.is_none()
    }
}

/// Per-language override for the zero-dependency stdio LSP bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspServerOverride {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Persistent configuration for the stdio LSP diagnostic bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspConfigV1 {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub servers: BTreeMap<String, LspServerOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub post_edit_diagnostics: bool,
}

impl Default for LspConfigV1 {
    fn default() -> Self {
        Self {
            enabled: true,
            servers: BTreeMap::new(),
            request_timeout_ms: None,
            post_edit_diagnostics: true,
        }
    }
}

/// Persisted LLM gateway configuration.
///
/// Raw credential values are never stored on disk; only the environment variable
/// name (`api_key_env`) is persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedGatewayConfig {
    pub provider_id: String,
    pub endpoint_url: String,
    pub default_model: String,
    #[serde(default)]
    pub api_format: GatewayApiFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
}

/// Tool schema loading strategy controlling Round 1 prompt overhead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolLoadingMode {
    /// Load only the 8 core workspace tools plus `load_tools` on Round 1; activate others on demand.
    #[default]
    Progressive,
    /// Load every built-in and MCP tool schema on Round 1.
    Full,
    /// Load only the 4 minimal tools (`read_file`, `edit_file`, `write_file`, `run_command`).
    Minimal,
    /// Load the 4 minimal tools plus `invoke_tool` and `load_tools` (4+2 dynamic discovery).
    SlimProgressive,
    /// Session-frozen deterministic router: `Minimal` for standard coding sessions without
    /// MCP or `PlanOnly` (both small and large repos), otherwise `SlimProgressive`.
    Auto,
}

impl ToolLoadingMode {
    /// Parses a tool loading mode name (`"progressive"`, `"full"`, `"minimal"`/`"minimal4"`,
    /// `"slim"`/`"slim_progressive"`/`"minimal6"`, or `"auto"`).
    #[must_use]
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "progressive" => Some(Self::Progressive),
            "full" => Some(Self::Full),
            "minimal" | "minimal4" => Some(Self::Minimal),
            "slim" | "slim_progressive" | "minimal6" => Some(Self::SlimProgressive),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// Returns the canonical wire/config string for this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Progressive => "progressive",
            Self::Full => "full",
            Self::Minimal => "minimal",
            Self::SlimProgressive => "slim_progressive",
            Self::Auto => "auto",
        }
    }
}

/// Persistent Soma configuration schema (version 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SomaConfigV1 {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<PersistedGatewayConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub tool_loading_mode: ToolLoadingMode,
    #[serde(default = "default_sandbox_profile")]
    pub sandbox_profile: String,
    #[serde(default = "default_sandbox_fail_closed")]
    pub sandbox_fail_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_endpoint_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_helper_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_container_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_auto_tool_rounds: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_tiers: Option<RoutingTiersConfigV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp: Option<LspConfigV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_cost_usd_limit: Option<UsdLimit>,
    #[serde(default = "default_auto_memory_recall")]
    pub auto_memory_recall: bool,
    #[serde(default = "default_auto_memory_max_hits")]
    pub auto_memory_max_hits: usize,
    #[serde(default = "default_auto_memory_max_bytes")]
    pub auto_memory_max_bytes: usize,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_tiers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub local_coprocessor_enabled: bool,
}

impl Default for SomaConfigV1 {
    fn default() -> Self {
        Self {
            version: SOMA_CONFIG_VERSION,
            gateway: None,
            default_permission_mode: None,
            tool_loading_mode: ToolLoadingMode::default(),
            sandbox_profile: DEFAULT_SANDBOX_PROFILE.to_string(),
            sandbox_fail_closed: true,
            sandbox_endpoint_url: None,
            sandbox_helper_path: None,
            sandbox_container_image: None,
            max_auto_tool_rounds: None,
            routing_tiers: None,
            lsp: None,
            hard_cost_usd_limit: None,
            auto_memory_recall: true,
            auto_memory_max_hits: DEFAULT_AUTO_MEMORY_MAX_HITS,
            auto_memory_max_bytes: DEFAULT_AUTO_MEMORY_MAX_BYTES,
            model_tiers: std::collections::BTreeMap::new(),
            local_coprocessor_enabled: false,
        }
    }
}

/// Diagnostic report describing which configuration layers and overrides were applied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSourceReport {
    pub loaded_files: Vec<String>,
    pub env_overrides_applied: Vec<String>,
    pub auto_detected_provider: Option<String>,
    pub has_resolved_auth: bool,
}

/// Effective configuration resolved across default, user, workspace, and environment layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConfig {
    pub config: SomaConfigV1,
    pub source_report: ConfigSourceReport,
    pub gateway_config: Option<GatewayConfig>,
    pub gateway_api_format: Option<GatewayApiFormat>,
}

/// Partial on-disk layer used so omitted fields do not clobber lower-precedence layers.
#[derive(Debug, Deserialize)]
struct PartialSomaConfigV1 {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    gateway: Option<PersistedGatewayConfig>,
    #[serde(default)]
    default_permission_mode: Option<PermissionMode>,
    #[serde(default)]
    tool_loading_mode: Option<ToolLoadingMode>,
    #[serde(default)]
    sandbox_profile: Option<String>,
    #[serde(default)]
    sandbox_fail_closed: Option<bool>,
    #[serde(default)]
    sandbox_endpoint_url: Option<String>,
    #[serde(default)]
    sandbox_helper_path: Option<String>,
    #[serde(default)]
    sandbox_container_image: Option<String>,
    #[serde(default)]
    max_auto_tool_rounds: Option<usize>,
    #[serde(default)]
    routing_tiers: Option<RoutingTiersConfigV1>,
    #[serde(default)]
    lsp: Option<LspConfigV1>,
    #[serde(default)]
    hard_cost_usd_limit: Option<UsdLimit>,
    #[serde(default)]
    auto_memory_recall: Option<bool>,
    #[serde(default)]
    auto_memory_max_hits: Option<usize>,
    #[serde(default)]
    auto_memory_max_bytes: Option<usize>,
    #[serde(default)]
    model_tiers: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    local_coprocessor_enabled: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
struct AutoDetectProviderSpec {
    env_var: &'static str,
    provider_id: &'static str,
    endpoint_url: &'static str,
    default_model: &'static str,
    api_format: GatewayApiFormat,
}

const AUTO_DETECT_PROVIDERS: &[AutoDetectProviderSpec] = &[
    AutoDetectProviderSpec {
        env_var: "OPENAI_API_KEY",
        provider_id: "openai",
        endpoint_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        api_format: GatewayApiFormat::OpenaiCompat,
    },
    AutoDetectProviderSpec {
        env_var: "ANTHROPIC_API_KEY",
        provider_id: "anthropic",
        endpoint_url: "https://api.anthropic.com",
        default_model: "claude-sonnet-4-20250514",
        api_format: GatewayApiFormat::AnthropicMessages,
    },
    AutoDetectProviderSpec {
        env_var: "GEMINI_API_KEY",
        provider_id: "gemini",
        endpoint_url: "https://generativelanguage.googleapis.com",
        default_model: "gemini-2.5-flash",
        api_format: GatewayApiFormat::OpenaiCompat,
    },
    AutoDetectProviderSpec {
        env_var: "DEEPSEEK_API_KEY",
        provider_id: "deepseek",
        endpoint_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        api_format: GatewayApiFormat::OpenaiCompat,
    },
];

/// Returns the platform default user-level configuration file path.
///
/// Uses `APPDATA` / `USERPROFILE` on Windows and `XDG_CONFIG_HOME` / `HOME` on Unix.
#[must_use]
pub fn default_user_config_path() -> Option<PathBuf> {
    default_user_config_path_with_env(|k| std::env::var(k).ok())
}

fn default_user_config_path_with_env<F>(env_lookup: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    #[cfg(windows)]
    {
        if let Some(appdata) = lookup_non_empty(&env_lookup, "APPDATA") {
            return Some(PathBuf::from(appdata).join("axon-soma").join("config.json"));
        }
        if let Some(profile) = lookup_non_empty(&env_lookup, "USERPROFILE") {
            return Some(
                PathBuf::from(profile)
                    .join("AppData")
                    .join("Roaming")
                    .join("axon-soma")
                    .join("config.json"),
            );
        }
        None
    }

    #[cfg(not(windows))]
    {
        if let Some(xdg) = lookup_non_empty(&env_lookup, "XDG_CONFIG_HOME") {
            return Some(PathBuf::from(xdg).join("axon-soma").join("config.json"));
        }
        if let Some(home) = lookup_non_empty(&env_lookup, "HOME") {
            return Some(
                PathBuf::from(home)
                    .join(".config")
                    .join("axon-soma")
                    .join("config.json"),
            );
        }
        None
    }
}

/// Validates that `name` is a safe environment variable name and not a raw credential value.
pub fn validate_api_key_env_name(name: &str) -> Result<(), SomaError> {
    if name.is_empty() {
        return Err(SomaError::InvalidRequest(
            "api_key_env must not be empty".to_string(),
        ));
    }

    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(SomaError::InvalidRequest(
            "api_key_env must contain only ASCII letters, digits, and underscores".to_string(),
        ));
    }

    let lower = name.to_ascii_lowercase();
    let forbidden_prefixes: &[&str] = &[
        // OpenAI
        concat!("sk", "_"),
        concat!("sk", "-"),
        // Google AI
        concat!("ai", "za"),
        // GitHub PATs
        concat!("gh", "p_"),
        concat!("gh", "o_"),
        concat!("gh", "u_"),
        concat!("gh", "s_"),
        concat!("gh", "r_"),
        concat!("github_", "pat_"),
        // Slack tokens
        concat!("xo", "xb"),
        concat!("xo", "xp"),
        concat!("xo", "xa"),
        concat!("xo", "xr"),
        concat!("xo", "xe"),
        // AWS access keys
        concat!("ak", "ia"),
        concat!("as", "ia"),
    ];

    if forbidden_prefixes
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Err(SomaError::InvalidRequest(
            "api_key_env looks like a raw provider credential rather than an environment variable name"
                .to_string(),
        ));
    }

    if name.len() > 40 && !name.contains('_') {
        return Err(SomaError::InvalidRequest(
            "api_key_env exceeds 40 characters without an underscore and looks like a raw credential"
                .to_string(),
        ));
    }

    Ok(())
}

/// Saves `config` atomically to `<workspace_root>/.soma/config.json`.
pub fn save_workspace_config(
    workspace_root: &Path,
    config: &SomaConfigV1,
) -> Result<PathBuf, SomaError> {
    let path = workspace_root.join(".soma").join("config.json");
    save_config_to_path(&path, config)?;
    Ok(path)
}

/// Saves `config` atomically to the platform default user config file
/// (`%APPDATA%\axon-soma\config.json` on Windows, `~/.config/axon-soma/config.json` on Unix).
pub fn save_user_config(config: &SomaConfigV1) -> Result<PathBuf, SomaError> {
    let path = default_user_config_path().ok_or_else(|| {
        SomaError::Io("unable to resolve platform default user config directory".to_string())
    })?;
    save_config_to_path(&path, config)?;
    Ok(path)
}

/// Saves `config` atomically to `path` via a sibling temporary file and rename.
pub fn save_config_to_path(path: &Path, config: &SomaConfigV1) -> Result<(), SomaError> {
    if config.version != SOMA_CONFIG_VERSION {
        return Err(SomaError::InvalidRequest(format!(
            "unsupported config version {}; expected {SOMA_CONFIG_VERSION}",
            config.version
        )));
    }

    if let Some(ref gateway) = config.gateway
        && let Some(ref env_name) = gateway.api_key_env
    {
        validate_api_key_env_name(env_name)?;
    }

    if let Some(ref routing) = config.routing_tiers {
        routing.validate_env_names()?;
    }

    if let Some(limit) = config.hard_cost_usd_limit {
        limit.validate()?;
    }

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| {
            SomaError::Io(format!(
                "failed to create config directory '{}': {err}",
                parent.display()
            ))
        })?;
    }

    let mut payload = serde_json::to_string_pretty(config)
        .map_err(|err| SomaError::Serialization(format!("failed to serialize config: {err}")))?;
    payload.push('\n');

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", Uuid::new_v4()));

    fs::write(&tmp_path, payload.as_bytes()).map_err(|err| {
        SomaError::Io(format!(
            "failed to write temporary config file '{}': {err}",
            tmp_path.display()
        ))
    })?;

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SomaError::Io(format!(
            "failed to atomically replace config file '{}': {err}",
            path.display()
        )));
    }

    Ok(())
}

/// Loads effective configuration using process environment variables.
///
/// Precedence: `env overrides > <workspace>/.soma/config.json > <user_config_dir>/axon-soma/config.json > default`.
pub fn load_effective_config(
    workspace_root: Option<&Path>,
    user_config_path: Option<&Path>,
) -> Result<ResolvedConfig, SomaError> {
    load_effective_config_with_env(workspace_root, user_config_path, |k| std::env::var(k).ok())
}

/// Loads effective configuration using an injectable environment variable lookup.
///
/// Precedence: `env overrides > <workspace>/.soma/config.json > <user_config_dir>/axon-soma/config.json > default`.
pub fn load_effective_config_with_env<F>(
    workspace_root: Option<&Path>,
    user_config_path: Option<&Path>,
    env_lookup: F,
) -> Result<ResolvedConfig, SomaError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut config = SomaConfigV1::default();
    let mut source_report = ConfigSourceReport::default();

    let resolved_user_path = user_config_path
        .map(Path::to_path_buf)
        .or_else(|| default_user_config_path_with_env(&env_lookup));
    if let Some(ref user_path) = resolved_user_path {
        apply_file_layer(user_path, &mut config, &mut source_report)?;
    }

    if let Some(ws_root) = workspace_root {
        let ws_path = ws_root.join(".soma").join("config.json");
        apply_file_layer(&ws_path, &mut config, &mut source_report)?;
    }

    if let Some(ref gateway) = config.gateway
        && let Some(ref env_name) = gateway.api_key_env
    {
        validate_api_key_env_name(env_name)?;
    }

    if let Some(ref routing) = config.routing_tiers {
        routing.validate_env_names()?;
    }

    if let Some(limit) = config.hard_cost_usd_limit {
        limit.validate()?;
    }

    if config.gateway.is_none() {
        for spec in AUTO_DETECT_PROVIDERS {
            if lookup_non_empty(&env_lookup, spec.env_var).is_some() {
                config.gateway = Some(PersistedGatewayConfig {
                    provider_id: spec.provider_id.to_string(),
                    endpoint_url: spec.endpoint_url.to_string(),
                    default_model: spec.default_model.to_string(),
                    api_format: spec.api_format,
                    api_key_env: Some(spec.env_var.to_string()),
                    timeout_ms: None,
                    reasoning_effort: None,
                    thinking_budget_tokens: None,
                });
                source_report.auto_detected_provider = Some(spec.provider_id.to_string());
                break;
            }
        }
    }

    apply_env_overrides(&env_lookup, &mut config, &mut source_report)?;

    let (gateway_config, gateway_api_format) = match config.gateway {
        Some(ref persisted) => {
            let auth = resolve_gateway_auth(persisted, &env_lookup)?;
            source_report.has_resolved_auth = matches!(auth, ProviderAuth::Bearer(_));
            let gw = GatewayConfig {
                provider_id: persisted.provider_id.clone(),
                endpoint_url: persisted.endpoint_url.clone(),
                default_model: persisted.default_model.clone(),
                auth,
                timeout_ms: persisted.timeout_ms.unwrap_or(DEFAULT_GATEWAY_TIMEOUT_MS),
                expected_provenance: UsageProvenance::RealProviderReceipt,
            };
            (Some(gw), Some(persisted.api_format))
        }
        None => (None, None),
    };

    Ok(ResolvedConfig {
        config,
        source_report,
        gateway_config,
        gateway_api_format,
    })
}

fn lookup_non_empty<F>(env_lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup(key)
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty())
}

fn apply_file_layer(
    path: &Path,
    config: &mut SomaConfigV1,
    report: &mut ConfigSourceReport,
) -> Result<(), SomaError> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(SomaError::Io(format!(
                "failed to read config file '{}': {err}",
                path.display()
            )));
        }
    };

    let layer: PartialSomaConfigV1 = serde_json::from_str(&raw).map_err(|err| {
        SomaError::Serialization(format!(
            "failed to parse config file '{}': {err}",
            path.display()
        ))
    })?;

    if let Some(version) = layer.version {
        if version != SOMA_CONFIG_VERSION {
            return Err(SomaError::InvalidRequest(format!(
                "unsupported config version {version} in '{}'; expected {SOMA_CONFIG_VERSION}",
                path.display()
            )));
        }
        config.version = version;
    }

    if let Some(gateway) = layer.gateway {
        if let Some(ref env_name) = gateway.api_key_env {
            validate_api_key_env_name(env_name)?;
        }
        config.gateway = Some(gateway);
    }

    if let Some(mode) = layer.default_permission_mode {
        config.default_permission_mode = Some(mode);
    }

    if let Some(tool_loading_mode) = layer.tool_loading_mode {
        config.tool_loading_mode = tool_loading_mode;
    }

    if let Some(profile) = layer
        .sandbox_profile
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        config.sandbox_profile = profile;
    }

    if let Some(fail_closed) = layer.sandbox_fail_closed {
        config.sandbox_fail_closed = fail_closed;
    }

    if let Some(endpoint) = layer
        .sandbox_endpoint_url
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        config.sandbox_endpoint_url = Some(endpoint);
    }

    if let Some(helper) = layer
        .sandbox_helper_path
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        config.sandbox_helper_path = Some(helper);
    }

    if let Some(image) = layer
        .sandbox_container_image
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        config.sandbox_container_image = Some(image);
    }

    if let Some(rounds) = layer.max_auto_tool_rounds {
        config.max_auto_tool_rounds = Some(rounds);
    }

    if let Some(routing) = layer.routing_tiers {
        routing.validate_env_names()?;
        config.routing_tiers = Some(routing);
    }

    if let Some(lsp) = layer.lsp {
        config.lsp = Some(lsp);
    }

    if let Some(limit) = layer.hard_cost_usd_limit {
        limit.validate()?;
        config.hard_cost_usd_limit = Some(limit);
    }

    if let Some(enabled) = layer.auto_memory_recall {
        config.auto_memory_recall = enabled;
    }

    if let Some(hits) = layer.auto_memory_max_hits {
        config.auto_memory_max_hits = hits.clamp(1, DEFAULT_AUTO_MEMORY_MAX_HITS);
    }

    if let Some(bytes) = layer.auto_memory_max_bytes {
        config.auto_memory_max_bytes = bytes.clamp(128, DEFAULT_AUTO_MEMORY_MAX_BYTES);
    }

    if let Some(tiers) = layer.model_tiers {
        for (tier, model) in tiers {
            let k = tier.trim().to_ascii_lowercase();
            let v = model.trim().to_string();
            if !k.is_empty() && !v.is_empty() {
                config.model_tiers.insert(k, v);
            }
        }
    }

    if let Some(enabled) = layer.local_coprocessor_enabled {
        config.local_coprocessor_enabled = enabled;
    }

    report.loaded_files.push(path.display().to_string());
    Ok(())
}

fn apply_env_overrides<F>(
    env_lookup: &F,
    config: &mut SomaConfigV1,
    report: &mut ConfigSourceReport,
) -> Result<(), SomaError>
where
    F: Fn(&str) -> Option<String>,
{
    let env_model = lookup_non_empty(env_lookup, "SOMA_MODEL");
    let env_endpoint = lookup_non_empty(env_lookup, "SOMA_ENDPOINT_URL");
    let env_provider = lookup_non_empty(env_lookup, "SOMA_PROVIDER_ID");

    if config.gateway.is_none()
        && let (Some(endpoint_url), Some(default_model)) = (&env_endpoint, &env_model)
    {
        config.gateway = Some(PersistedGatewayConfig {
            provider_id: env_provider.clone().unwrap_or_else(|| "custom".to_string()),
            endpoint_url: endpoint_url.clone(),
            default_model: default_model.clone(),
            api_format: GatewayApiFormat::OpenaiCompat,
            api_key_env: None,
            timeout_ms: None,
            reasoning_effort: None,
            thinking_budget_tokens: None,
        });
        if env_provider.is_some() {
            report
                .env_overrides_applied
                .push("SOMA_PROVIDER_ID".to_string());
        }
        report
            .env_overrides_applied
            .push("SOMA_ENDPOINT_URL".to_string());
        report.env_overrides_applied.push("SOMA_MODEL".to_string());
    } else if let Some(ref mut gateway) = config.gateway {
        if let Some(provider_id) = env_provider {
            gateway.provider_id = provider_id;
            report
                .env_overrides_applied
                .push("SOMA_PROVIDER_ID".to_string());
        }
        if let Some(endpoint_url) = env_endpoint {
            gateway.endpoint_url = endpoint_url;
            report
                .env_overrides_applied
                .push("SOMA_ENDPOINT_URL".to_string());
        }
        if let Some(model) = env_model {
            gateway.default_model = model;
            report.env_overrides_applied.push("SOMA_MODEL".to_string());
        }
    }

    if let Some(raw_mode) = lookup_non_empty(env_lookup, "SOMA_PERMISSION_MODE") {
        let mode = PermissionMode::parse_str(&raw_mode).ok_or_else(|| {
            SomaError::InvalidRequest(format!(
                "invalid SOMA_PERMISSION_MODE '{raw_mode}': expected one of plan_only, safe_auto, auto_edit, ask_all"
            ))
        })?;
        config.default_permission_mode = Some(mode);
        report
            .env_overrides_applied
            .push("SOMA_PERMISSION_MODE".to_string());
    }

    if let Some(raw_tool_mode) = lookup_non_empty(env_lookup, "SOMA_TOOL_LOADING_MODE") {
        let mode = ToolLoadingMode::parse_str(&raw_tool_mode).ok_or_else(|| {
            SomaError::InvalidRequest(format!(
                "invalid SOMA_TOOL_LOADING_MODE '{raw_tool_mode}': expected one of progressive, full, minimal, slim_progressive, auto"
            ))
        })?;
        config.tool_loading_mode = mode;
        report
            .env_overrides_applied
            .push("SOMA_TOOL_LOADING_MODE".to_string());
    }

    if let Some(profile) = lookup_non_empty(env_lookup, "SOMA_SANDBOX_PROFILE") {
        config.sandbox_profile = profile;
        report
            .env_overrides_applied
            .push("SOMA_SANDBOX_PROFILE".to_string());
    }

    if let Some(raw_fc) = lookup_non_empty(env_lookup, "SOMA_SANDBOX_FAIL_CLOSED") {
        let parsed = match raw_fc.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => {
                return Err(SomaError::InvalidRequest(format!(
                    "invalid SOMA_SANDBOX_FAIL_CLOSED '{raw_fc}': expected true/false/1/0"
                )));
            }
        };
        config.sandbox_fail_closed = parsed;
        report
            .env_overrides_applied
            .push("SOMA_SANDBOX_FAIL_CLOSED".to_string());
    }

    if let Some(endpoint) = lookup_non_empty(env_lookup, "SOMA_SANDBOX_ENDPOINT_URL") {
        config.sandbox_endpoint_url = Some(endpoint);
        report
            .env_overrides_applied
            .push("SOMA_SANDBOX_ENDPOINT_URL".to_string());
    }

    if let Some(helper) = lookup_non_empty(env_lookup, "SOMA_SANDBOX_HELPER") {
        config.sandbox_helper_path = Some(helper);
        report
            .env_overrides_applied
            .push("SOMA_SANDBOX_HELPER".to_string());
    }

    if let Some(image) = lookup_non_empty(env_lookup, "SOMA_SANDBOX_CONTAINER_IMAGE") {
        config.sandbox_container_image = Some(image);
        report
            .env_overrides_applied
            .push("SOMA_SANDBOX_CONTAINER_IMAGE".to_string());
    }

    if let Some(raw_rounds) = lookup_non_empty(env_lookup, "SOMA_MAX_TOOL_ROUNDS") {
        let rounds = raw_rounds.parse::<usize>().map_err(|_| {
            SomaError::InvalidRequest(format!(
                "invalid SOMA_MAX_TOOL_ROUNDS '{raw_rounds}': expected positive integer"
            ))
        })?;
        if rounds == 0 || rounds > MAX_ALLOWED_AUTO_TOOL_ROUNDS {
            return Err(SomaError::InvalidRequest(format!(
                "SOMA_MAX_TOOL_ROUNDS must be between 1 and {MAX_ALLOWED_AUTO_TOOL_ROUNDS}, got {rounds}"
            )));
        }
        config.max_auto_tool_rounds = Some(rounds);
        report
            .env_overrides_applied
            .push("SOMA_MAX_TOOL_ROUNDS".to_string());
    }

    if let Some(raw_cp) = lookup_non_empty(env_lookup, "SOMA_LOCAL_COPROCESSOR") {
        let parsed = match raw_cp.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => {
                return Err(SomaError::InvalidRequest(format!(
                    "invalid SOMA_LOCAL_COPROCESSOR '{raw_cp}': expected true/false/1/0"
                )));
            }
        };
        config.local_coprocessor_enabled = parsed;
        report
            .env_overrides_applied
            .push("SOMA_LOCAL_COPROCESSOR".to_string());
    }

    Ok(())
}

fn resolve_gateway_auth<F>(
    gateway: &PersistedGatewayConfig,
    env_lookup: &F,
) -> Result<ProviderAuth, SomaError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(ref env_var) = gateway.api_key_env {
        validate_api_key_env_name(env_var)?;
        return Ok(match lookup_non_empty(env_lookup, env_var) {
            Some(secret) => ProviderAuth::Bearer(secret),
            None => ProviderAuth::None,
        });
    }

    for spec in AUTO_DETECT_PROVIDERS {
        if gateway.provider_id.eq_ignore_ascii_case(spec.provider_id)
            && let Some(secret) = lookup_non_empty(env_lookup, spec.env_var)
        {
            return Ok(ProviderAuth::Bearer(secret));
        }
    }

    Ok(ProviderAuth::None)
}

/// Builds a [`ModelTierRouter`] from persisted [`RoutingTiersConfigV1`] using an injectable
/// environment lookup for resolving `api_key_env` references.
pub fn build_tier_router_from_config<F>(
    routing: &RoutingTiersConfigV1,
    env_lookup: F,
) -> Result<Option<ModelTierRouter>, SomaError>
where
    F: Fn(&str) -> Option<String>,
{
    routing.validate_env_names()?;
    let entries = [
        (ModelTier::Planner, "planner", &routing.planner),
        (ModelTier::Executor, "executor", &routing.executor),
        (ModelTier::Fast, "fast", &routing.fast),
        (ModelTier::Fallback, "fallback", &routing.fallback),
    ];

    let mut tier_configs = Vec::new();
    for (tier, route_id, maybe_spec) in entries {
        let Some(spec) = maybe_spec else {
            continue;
        };
        let protocol = match spec.api_format {
            GatewayApiFormat::OpenaiCompat => WireProtocol::OpenAiChat,
            GatewayApiFormat::OpenaiResponses => WireProtocol::OpenAiResponses,
            GatewayApiFormat::AnthropicMessages => WireProtocol::AnthropicMessages,
            GatewayApiFormat::GeminiNative => WireProtocol::GeminiNative,
            GatewayApiFormat::AxonProtocol => {
                return Err(SomaError::InvalidRequest(format!(
                    "routing tier '{route_id}' does not support legacy axon_protocol format"
                )));
            }
        };
        let auth = if let Some(ref env_var) = spec.api_key_env {
            validate_api_key_env_name(env_var)?;
            match lookup_non_empty(&env_lookup, env_var) {
                Some(secret) => ProviderAuth::Bearer(secret),
                None => ProviderAuth::None,
            }
        } else {
            let mut found = ProviderAuth::None;
            for auto in AUTO_DETECT_PROVIDERS {
                if spec.provider_id.eq_ignore_ascii_case(auto.provider_id)
                    && let Some(secret) = lookup_non_empty(&env_lookup, auto.env_var)
                {
                    found = ProviderAuth::Bearer(secret);
                    break;
                }
            }
            found
        };

        let gw_cfg = GatewayConfig {
            provider_id: spec.provider_id.clone(),
            endpoint_url: spec.endpoint_url.clone(),
            default_model: spec.model.clone(),
            auth,
            timeout_ms: spec.timeout_ms.unwrap_or(DEFAULT_GATEWAY_TIMEOUT_MS),
            expected_provenance: spec
                .expected_provenance
                .unwrap_or(UsageProvenance::RealProviderReceipt),
        };

        let mut target =
            RouteTarget::new(route_id, gw_cfg, protocol).with_model(spec.model.clone());
        if let Some(ref effort) = spec.reasoning_effort {
            target = target.with_reasoning_effort(effort.clone());
        }
        if let Some(budget) = spec.thinking_budget_tokens {
            target = target.with_thinking_budget_tokens(budget);
        }
        tier_configs.push(TierConfig::new(tier, vec![target]));
    }

    if tier_configs.is_empty() {
        return Ok(None);
    }
    Ok(Some(ModelTierRouter::new(tier_configs)?))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn env_from_pairs(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn layering_precedence_default_user_workspace_env() {
        let tmp = tempdir().unwrap();
        let user_path = tmp.path().join("user").join("config.json");
        let workspace_root = tmp.path().join("workspace");

        // 1. Default only (no files, no env)
        let resolved_default = load_effective_config_with_env(
            Some(&workspace_root),
            Some(&user_path),
            env_from_pairs(&[]),
        )
        .unwrap();
        assert_eq!(resolved_default.config, SomaConfigV1::default());
        assert_eq!(resolved_default.config.version, SOMA_CONFIG_VERSION);
        assert_eq!(
            resolved_default.config.sandbox_profile,
            "workspace_standard"
        );
        assert!(resolved_default.gateway_config.is_none());
        assert!(resolved_default.gateway_api_format.is_none());
        assert!(resolved_default.source_report.loaded_files.is_empty());
        assert!(!resolved_default.source_report.has_resolved_auth);

        // 2. User config overrides default
        let user_cfg = SomaConfigV1 {
            version: SOMA_CONFIG_VERSION,
            gateway: Some(PersistedGatewayConfig {
                provider_id: "user-provider".to_string(),
                endpoint_url: "https://user.example.com/v1".to_string(),
                default_model: "user-model".to_string(),
                api_format: GatewayApiFormat::OpenaiCompat,
                api_key_env: Some("USER_GATEWAY_KEY".to_string()),
                timeout_ms: Some(30_000),
                reasoning_effort: Some("medium".to_string()),
                thinking_budget_tokens: None,
            }),
            default_permission_mode: Some(PermissionMode::AskAll),
            sandbox_profile: "user_profile".to_string(),
            sandbox_fail_closed: true,
            sandbox_endpoint_url: None,
            sandbox_helper_path: None,
            sandbox_container_image: None,
            max_auto_tool_rounds: Some(15),
            ..SomaConfigV1::default()
        };
        save_config_to_path(&user_path, &user_cfg).unwrap();

        let resolved_user = load_effective_config_with_env(
            Some(&workspace_root),
            Some(&user_path),
            env_from_pairs(&[]),
        )
        .unwrap();
        assert_eq!(resolved_user.config, user_cfg);
        assert_eq!(resolved_user.source_report.loaded_files.len(), 1);

        // 3. Workspace config overrides user config (partial JSON preserves user sandbox_profile)
        let ws_dir = workspace_root.join(".soma");
        fs::create_dir_all(&ws_dir).unwrap();
        fs::write(
            ws_dir.join("config.json"),
            r#"{
  "version": 1,
  "gateway": {
    "provider_id": "ws-provider",
    "endpoint_url": "https://ws.example.com/v1",
    "default_model": "ws-model",
    "api_format": "anthropic_messages",
    "api_key_env": "WS_GATEWAY_KEY",
    "timeout_ms": 45000
  },
  "default_permission_mode": "auto_edit",
  "max_auto_tool_rounds": 25
}"#,
        )
        .unwrap();

        let resolved_ws = load_effective_config_with_env(
            Some(&workspace_root),
            Some(&user_path),
            env_from_pairs(&[]),
        )
        .unwrap();
        assert_eq!(resolved_ws.source_report.loaded_files.len(), 2);
        assert_eq!(resolved_ws.config.sandbox_profile, "user_profile");
        assert_eq!(
            resolved_ws.config.default_permission_mode,
            Some(PermissionMode::AutoEdit)
        );
        assert_eq!(resolved_ws.config.max_auto_tool_rounds, Some(25));
        assert_eq!(
            resolved_ws.config.gateway.as_ref().unwrap().provider_id,
            "ws-provider"
        );
        assert_eq!(
            resolved_ws.gateway_api_format,
            Some(GatewayApiFormat::AnthropicMessages)
        );

        // 4. Env overrides workspace config
        let synthetic_token = format!("placeholder-{}-token", "ws");
        let resolved_env = load_effective_config_with_env(
            Some(&workspace_root),
            Some(&user_path),
            env_from_pairs(&[
                ("WS_GATEWAY_KEY", &synthetic_token),
                ("SOMA_PROVIDER_ID", "env-provider"),
                ("SOMA_ENDPOINT_URL", "https://env.example.com/v1"),
                ("SOMA_MODEL", "env-model"),
                ("SOMA_PERMISSION_MODE", "plan_only"),
                ("SOMA_SANDBOX_PROFILE", "strict_sandbox"),
                ("SOMA_MAX_TOOL_ROUNDS", "42"),
            ]),
        )
        .unwrap();

        assert_eq!(resolved_env.config.sandbox_profile, "strict_sandbox");
        assert_eq!(
            resolved_env.config.default_permission_mode,
            Some(PermissionMode::PlanOnly)
        );
        assert_eq!(resolved_env.config.max_auto_tool_rounds, Some(42));
        assert!(resolved_env.source_report.has_resolved_auth);
        for key in [
            "SOMA_PROVIDER_ID",
            "SOMA_ENDPOINT_URL",
            "SOMA_MODEL",
            "SOMA_PERMISSION_MODE",
            "SOMA_SANDBOX_PROFILE",
            "SOMA_MAX_TOOL_ROUNDS",
        ] {
            assert!(
                resolved_env
                    .source_report
                    .env_overrides_applied
                    .iter()
                    .any(|applied| applied == key),
                "expected {key} in env_overrides_applied"
            );
        }

        let gw = resolved_env.gateway_config.as_ref().unwrap();
        assert_eq!(gw.provider_id, "env-provider");
        assert_eq!(gw.endpoint_url, "https://env.example.com/v1");
        assert_eq!(gw.default_model, "env-model");
        assert_eq!(gw.timeout_ms, 45_000);
        assert_eq!(gw.expected_provenance, UsageProvenance::RealProviderReceipt);
        assert_eq!(gw.auth, ProviderAuth::Bearer(synthetic_token.clone()));

        let debug_out = format!("{resolved_env:?}");
        assert!(!debug_out.contains(&synthetic_token));
        assert!(debug_out.contains("[REDACTED]"));
    }

    #[test]
    fn auto_detects_all_four_providers_and_redacts_debug() {
        let cases = [
            (
                "OPENAI_API_KEY",
                "openai",
                "https://api.openai.com/v1",
                "gpt-4o-mini",
                GatewayApiFormat::OpenaiCompat,
            ),
            (
                "ANTHROPIC_API_KEY",
                "anthropic",
                "https://api.anthropic.com",
                "claude-sonnet-4-20250514",
                GatewayApiFormat::AnthropicMessages,
            ),
            (
                "GEMINI_API_KEY",
                "gemini",
                "https://generativelanguage.googleapis.com",
                "gemini-2.5-flash",
                GatewayApiFormat::OpenaiCompat,
            ),
            (
                "DEEPSEEK_API_KEY",
                "deepseek",
                "https://api.deepseek.com/v1",
                "deepseek-chat",
                GatewayApiFormat::OpenaiCompat,
            ),
        ];

        for (env_var, expected_provider, expected_endpoint, expected_model, expected_format) in
            cases
        {
            let synthetic_val = format!("synthetic-placeholder-{expected_provider}-value");
            let resolved = load_effective_config_with_env(
                None,
                None,
                env_from_pairs(&[(env_var, &synthetic_val)]),
            )
            .unwrap();

            assert_eq!(
                resolved.source_report.auto_detected_provider.as_deref(),
                Some(expected_provider)
            );
            assert!(resolved.source_report.has_resolved_auth);
            assert_eq!(resolved.gateway_api_format, Some(expected_format));

            let gw = resolved.gateway_config.as_ref().unwrap();
            assert_eq!(gw.provider_id, expected_provider);
            assert_eq!(gw.endpoint_url, expected_endpoint);
            assert_eq!(gw.default_model, expected_model);
            assert_eq!(gw.timeout_ms, DEFAULT_GATEWAY_TIMEOUT_MS);
            assert_eq!(gw.expected_provenance, UsageProvenance::RealProviderReceipt);
            assert_eq!(gw.auth, ProviderAuth::Bearer(synthetic_val.clone()));

            let debug_output = format!("{resolved:?}");
            assert!(
                !debug_output.contains(&synthetic_val),
                "debug output leaked credential for {expected_provider}"
            );
            assert!(debug_output.contains("[REDACTED]"));
        }
    }

    #[test]
    fn api_key_env_guard_rejects_invalid_and_allows_valid_names() {
        for valid in [
            "OPENAI_API_KEY",
            "MY_CUSTOM_API_KEY",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "DEEPSEEK_API_KEY",
            "LOCAL_LLM_TOKEN_2",
        ] {
            assert!(
                validate_api_key_env_name(valid).is_ok(),
                "expected '{valid}' to be accepted"
            );
        }

        let long_no_underscore = "A".repeat(41);
        let openai_prefixed = format!("{}{}", concat!("sk", "_"), "placeholder_value");
        let google_prefixed = format!("{}{}", concat!("AI", "za"), "SyPlaceholderValue");
        let github_prefixed = format!("{}{}", concat!("gh", "p_"), "placeholdervalue123");
        let slack_prefixed = format!("{}{}", concat!("xo", "xb"), "_placeholder_value");
        let aws_prefixed = format!("{}{}", concat!("AK", "IA"), "1234567890ABCDEF");

        for invalid in [
            "",
            "OPENAI API KEY",
            "KEY:VALUE",
            "KEY=VALUE",
            "path/to/key",
            "path\\to\\key",
            "hyphen-not-allowed",
            long_no_underscore.as_str(),
            openai_prefixed.as_str(),
            google_prefixed.as_str(),
            github_prefixed.as_str(),
            slack_prefixed.as_str(),
            aws_prefixed.as_str(),
        ] {
            assert!(
                matches!(
                    validate_api_key_env_name(invalid),
                    Err(SomaError::InvalidRequest(_))
                ),
                "expected '{invalid}' to be rejected"
            );
        }

        // Guard also blocks saving a workspace config containing an invalid api_key_env
        let tmp = tempdir().unwrap();
        let bad_cfg = SomaConfigV1 {
            gateway: Some(PersistedGatewayConfig {
                provider_id: "openai".to_string(),
                endpoint_url: "https://api.openai.com/v1".to_string(),
                default_model: "gpt-4o-mini".to_string(),
                api_format: GatewayApiFormat::OpenaiCompat,
                api_key_env: Some(openai_prefixed),
                timeout_ms: None,
                reasoning_effort: None,
                thinking_budget_tokens: None,
            }),
            ..SomaConfigV1::default()
        };
        let err = save_workspace_config(tmp.path(), &bad_cfg).unwrap_err();
        assert!(matches!(err, SomaError::InvalidRequest(_)));
        assert!(!tmp.path().join(".soma").join("config.json").exists());
    }

    #[test]
    fn save_and_reload_roundtrip_preserves_fields_without_persisting_secrets() {
        let tmp = tempdir().unwrap();
        let original = SomaConfigV1 {
            version: SOMA_CONFIG_VERSION,
            gateway: Some(PersistedGatewayConfig {
                provider_id: "anthropic".to_string(),
                endpoint_url: "https://api.anthropic.com".to_string(),
                default_model: "claude-sonnet-4-20250514".to_string(),
                api_format: GatewayApiFormat::AnthropicMessages,
                api_key_env: Some("MY_CUSTOM_API_KEY".to_string()),
                timeout_ms: Some(90_000),
                reasoning_effort: Some("high".to_string()),
                thinking_budget_tokens: Some(4096),
            }),
            default_permission_mode: Some(PermissionMode::SafeAuto),
            sandbox_profile: "workspace_standard".to_string(),
            sandbox_fail_closed: true,
            sandbox_endpoint_url: None,
            sandbox_helper_path: None,
            sandbox_container_image: None,
            max_auto_tool_rounds: Some(20),
            ..SomaConfigV1::default()
        };

        let saved_path = save_workspace_config(tmp.path(), &original).unwrap();
        assert_eq!(saved_path, tmp.path().join(".soma").join("config.json"));

        let synthetic_token = format!("roundtrip-placeholder-{}", 999);
        let on_disk = fs::read_to_string(&saved_path).unwrap();
        assert!(on_disk.contains("MY_CUSTOM_API_KEY"));
        assert!(!on_disk.contains(&synthetic_token));

        let reloaded = load_effective_config_with_env(
            Some(tmp.path()),
            None,
            env_from_pairs(&[("MY_CUSTOM_API_KEY", &synthetic_token)]),
        )
        .unwrap();

        assert_eq!(reloaded.config, original);
        assert!(reloaded.source_report.has_resolved_auth);
        assert_eq!(
            reloaded.gateway_api_format,
            Some(GatewayApiFormat::AnthropicMessages)
        );
        let gw = reloaded.gateway_config.unwrap();
        assert_eq!(gw.timeout_ms, 90_000);
        assert_eq!(gw.expected_provenance, UsageProvenance::RealProviderReceipt);
        assert_eq!(gw.auth, ProviderAuth::Bearer(synthetic_token));
    }

    #[test]
    fn malformed_json_config_returns_clean_soma_error() {
        let tmp = tempdir().unwrap();
        let soma_dir = tmp.path().join(".soma");
        fs::create_dir_all(&soma_dir).unwrap();
        fs::write(soma_dir.join("config.json"), "{ invalid json !!!").unwrap();

        let err = load_effective_config_with_env(Some(tmp.path()), None, env_from_pairs(&[]))
            .unwrap_err();
        assert!(matches!(err, SomaError::Serialization(_)));
    }
}
