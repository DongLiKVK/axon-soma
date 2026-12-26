use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use axon_protocol::{AttributedFragment, SegmentKind, TrustTier};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::SomaError;
pub use crate::skills_discovery::{
    DEFAULT_SKILL_BODY_ERROR_BYTES, DEFAULT_SKILL_BODY_WARN_BYTES, DEFAULT_SKILL_DESC_WARN_BYTES,
    DEFAULT_SKILLS_TOTAL_WARN_BYTES, SkillDiagnostic, SkillDiagnosticSeverity, SkillLintLimits,
    SkillValidationReport, SkillsDirectoryLintReport, lint_skills_directory,
    lint_skills_directory_with_limits, lint_workspace_skills, validate_skill_package,
    validate_skill_package_with_limits,
};

/// Current stable major contract version for declarative Axon Soma extensions.
pub const EXTENSION_CONTRACT_VERSION: u32 = 1;

/// Capabilities guaranteed by this Axon Soma runtime under Contract v1.
pub const SUPPORTED_EXTENSION_CAPABILITIES: &[&str] = &[
    "skills.v1",
    "mcp.stdio.v1",
    "mcp.http.v1",
    "hooks.v1",
    "hooks.v2",
];

/// Frozen Contract v1 capabilities accepted in manifests for compatibility but currently inactive.
pub const FROZEN_EXTENSION_CAPABILITIES: &[&str] = &["presets.routing.v1", "ui.theme.v1"];

/// Allowlisted CSS custom property keys that `ui.theme.v1` extensions may customize.
pub const ALLOWED_THEME_TOKEN_KEYS: &[&str] = &[
    "--accent",
    "--accent-soft",
    "--accent-ink",
    "--bg-canvas",
    "--bg-rail",
    "--bg-surface",
    "--bg-user-bubble",
];

/// Security-breaking capabilities that are permanently forbidden from extensions.
const FORBIDDEN_CAPABILITIES: &[&str] = &[
    "bypass.approval",
    "bypass.l0",
    "override.provenance",
    "kernel.unsafe",
];

const STATE_FILE_NAME: &str = "_state.json";
const MANIFEST_FILE_NAME: &str = "soma-extension.json";
pub(crate) const SHELL_METACHARS: &[char] = &['|', '&', ';', '`', '$', '>', '<', '\r', '\n'];
const MAX_THEME_TOKEN_VALUE_BYTES: usize = 128;

fn default_true() -> bool {
    true
}

/// Declarative v1 extension manifest.
///
/// Additive-only contract: unknown fields from future versions are silently ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifestV1 {
    pub manifest_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    #[serde(default)]
    pub skills: Vec<ExtensionSkillV1>,
    #[serde(default)]
    pub mcp_servers: Vec<ExtensionMcpServerV1>,
    #[serde(default)]
    pub http_mcp_servers: Vec<crate::McpHttpConfig>,
    #[serde(default)]
    pub hooks: Vec<ExtensionHookV1>,
    #[serde(default)]
    pub policy_hints: Option<ExtensionPolicyHintV1>,
    #[serde(default)]
    pub theme_tokens: BTreeMap<String, String>,
}

/// Declarative skill prompt fragment provided by a v1 extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionSkillV1 {
    pub id: String,
    pub title: String,
    pub prompt_fragment: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_hint: Option<String>,
}

/// Out-of-process MCP stdio server declared by a v1 extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionMcpServerV1 {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
    #[serde(default)]
    pub read_only_hint: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Lifecycle event supported by declarative `hooks.v1` and `hooks.v2` extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEventV1 {
    PreToolUse,
    PostToolUse,
    Stop,
    SessionStart,
    UserPromptSubmit,
    PreCompact,
    SubagentStop,
    Notification,
}

/// Declarative subprocess hook declared by a v1 extension manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionHookV1 {
    pub event: HookEventV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_pattern: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub fail_closed: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveExtensionHook {
    pub extension_id: String,
    pub source_dir: PathBuf,
    pub hook: ExtensionHookV1,
}

/// Runtime state of an extension's out-of-process MCP servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpRuntimeStatus {
    Running,
    Degraded,
    Stopped,
}

/// Advisory routing hint contributed by an active `presets.routing.v1` extension.
///
/// Never overrides explicit user `/v1/gateway` settings or elevates `free_pool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRoutingHint {
    pub extension_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_cost_tier: Option<String>,
    pub advisory_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveMcpExtensionSpec {
    pub extension_id: String,
    pub scope_id: Uuid,
    pub source_dir: PathBuf,
    pub servers: Vec<ExtensionMcpServerV1>,
    pub http_servers: Vec<crate::McpHttpConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpExtensionRuntimeSnapshot {
    pub status: McpRuntimeStatus,
    pub tools: Vec<String>,
    pub diagnostic: Option<String>,
}

/// Advisory routing hints declared by a v1 extension (never overrides user/L0 policy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionPolicyHintV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_cost_tier: Option<String>,
}

/// Isolated health state of an extension record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionHealth {
    Active,
    Disabled,
    Incompatible,
    Degraded,
}

/// Temporal activation scope torn down cleanly when an extension is disabled or removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionScope {
    pub scope_id: Uuid,
    pub enabled_at_ms: u64,
    pub active_skills: usize,
    pub active_mcp_servers: usize,
}

/// Public status view of one extension entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionRecordView {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub manifest_version: Option<u32>,
    pub enabled: bool,
    pub health: ExtensionHealth,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    pub skills_count: usize,
    pub mcp_servers_count: usize,
    #[serde(default)]
    pub hooks_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_runtime_status: Option<McpRuntimeStatus>,
    #[serde(default)]
    pub mcp_tools_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub theme_tokens: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_scope: Option<ExtensionScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    pub source_dir: String,
}

/// Summary returned by `GET /v1/extensions` and `POST /v1/extensions/reload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionsOverview {
    pub contract_version: u32,
    pub supported_capabilities: Vec<String>,
    pub extensions_dir: String,
    pub extensions: Vec<ExtensionRecordView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_routing_hints: Vec<ActiveRoutingHint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub active_theme_tokens: BTreeMap<String, String>,
}

/// Request payload for `POST /v1/extensions/install`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallExtensionRequest {
    pub manifest: Value,
    #[serde(default = "default_true")]
    pub enable: bool,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Request payload for `POST /v1/extensions/{id}/toggle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToggleExtensionRequest {
    pub enabled: bool,
    #[serde(default)]
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone)]
struct LoadedExtension {
    view: ExtensionRecordView,
    manifest: Option<ExtensionManifestV1>,
}

/// Fault-isolated registry of declarative v1 extensions stored under `<data_dir>/extensions/`.
#[derive(Debug)]
pub struct ExtensionRegistry {
    dir: PathBuf,
    state_path: PathBuf,
    enabled_state: BTreeMap<String, bool>,
    records: BTreeMap<String, LoadedExtension>,
}

impl ExtensionRegistry {
    /// Opens or creates the extensions directory and loads every extension in isolation.
    pub fn open(dir: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&dir).map_err(|err| SomaError::Io(err.to_string()))?;
        let state_path = dir.join(STATE_FILE_NAME);
        let enabled_state = load_enabled_state(&state_path);
        let mut registry = Self {
            dir,
            state_path,
            enabled_state,
            records: BTreeMap::new(),
        };
        registry.reload();
        Ok(registry)
    }

    /// Scans the extensions directory and reloads every manifest with single-point fault isolation.
    pub fn reload(&mut self) -> ExtensionsOverview {
        self.enabled_state = load_enabled_state(&self.state_path);
        let mut next_records = BTreeMap::new();

        if let Ok(entries) = fs::read_dir(&self.dir) {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for path in paths {
                if !path.is_dir() {
                    continue;
                }
                let Some(folder_name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if folder_name == "_state" || folder_name.starts_with('.') {
                    continue;
                }
                let loaded = load_single_extension(&path, folder_name, &self.enabled_state, 0);
                next_records.insert(loaded.view.id.clone(), loaded);
            }
        }

        // Preserve any previously allocated active scope IDs for extensions that stayed Active
        // with an identical manifest; manifest changes force a new scope so MCP processes restart.
        for (id, loaded) in &mut next_records {
            if loaded.view.health == ExtensionHealth::Active
                && let Some(prev) = self.records.get(id)
                && prev.view.health == ExtensionHealth::Active
                && prev.manifest == loaded.manifest
                && prev.view.active_scope.is_some()
            {
                loaded.view.active_scope = prev.view.active_scope.clone();
            }
        }

        self.records = next_records;
        self.overview()
    }

    /// Returns a snapshot of the contract version, supported capabilities, and loaded extensions.
    #[must_use]
    pub fn overview(&self) -> ExtensionsOverview {
        ExtensionsOverview {
            contract_version: EXTENSION_CONTRACT_VERSION,
            supported_capabilities: SUPPORTED_EXTENSION_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            extensions_dir: self.dir.display().to_string(),
            extensions: self.records.values().map(|r| r.view.clone()).collect(),
            active_routing_hints: self.active_routing_hints(),
            active_theme_tokens: self.active_theme_tokens(),
        }
    }

    /// Returns advisory routing hints from active extensions (frozen; currently returns empty).
    #[must_use]
    pub fn active_routing_hints(&self) -> Vec<ActiveRoutingHint> {
        Vec::new()
    }

    /// Returns allowlisted `ui.theme.v1` tokens across active extensions (frozen; currently returns empty).
    #[must_use]
    pub fn active_theme_tokens(&self) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    pub(crate) fn active_mcp_specs(&self) -> Vec<ActiveMcpExtensionSpec> {
        let mut out = Vec::new();
        for (ext_id, loaded) in &self.records {
            if loaded.view.health != ExtensionHealth::Active || !loaded.view.enabled {
                continue;
            }
            let (Some(manifest), Some(scope)) = (&loaded.manifest, &loaded.view.active_scope)
            else {
                continue;
            };
            if manifest.mcp_servers.is_empty() && manifest.http_mcp_servers.is_empty() {
                continue;
            }
            out.push(ActiveMcpExtensionSpec {
                extension_id: ext_id.clone(),
                scope_id: scope.scope_id,
                source_dir: PathBuf::from(&loaded.view.source_dir),
                servers: manifest.mcp_servers.clone(),
                http_servers: manifest.http_mcp_servers.clone(),
            });
        }
        out
    }

    pub(crate) fn mark_runtime_degraded(
        &mut self,
        id: &str,
        diagnostic: String,
    ) -> Option<ExtensionRecordView> {
        let loaded = self.records.get_mut(id)?;
        loaded.view.health = ExtensionHealth::Degraded;
        loaded.view.active_scope = None;
        loaded.view.diagnostic = Some(diagnostic);
        loaded.view.mcp_runtime_status = Some(McpRuntimeStatus::Degraded);
        loaded.view.mcp_tools.clear();
        loaded.view.mcp_tools_count = 0;
        Some(loaded.view.clone())
    }

    #[allow(dead_code)]
    pub(crate) fn active_hooks(&self, event: HookEventV1) -> Vec<ActiveExtensionHook> {
        let mut out = Vec::new();
        for (ext_id, loaded) in &self.records {
            if loaded.view.health != ExtensionHealth::Active || !loaded.view.enabled {
                continue;
            }
            let Some(manifest) = &loaded.manifest else {
                continue;
            };
            let source_dir = PathBuf::from(&loaded.view.source_dir);
            for hook in &manifest.hooks {
                if hook.event == event {
                    out.push(ActiveExtensionHook {
                        extension_id: ext_id.clone(),
                        source_dir: source_dir.clone(),
                        hook: hook.clone(),
                    });
                }
            }
        }
        out
    }

    #[allow(dead_code)]
    pub(crate) fn mark_hook_degraded(
        &mut self,
        id: &str,
        diagnostic: String,
    ) -> Option<ExtensionRecordView> {
        let loaded = self.records.get_mut(id)?;
        loaded.view.health = ExtensionHealth::Degraded;
        loaded.view.active_scope = None;
        loaded.view.diagnostic = Some(diagnostic);
        if loaded.view.mcp_servers_count > 0 {
            loaded.view.mcp_runtime_status = Some(McpRuntimeStatus::Degraded);
        }
        Some(loaded.view.clone())
    }

    pub(crate) fn prepare_restart(
        &mut self,
        id: &str,
        timestamp_ms: u64,
    ) -> Result<ActiveMcpExtensionSpec, SomaError> {
        validate_extension_id(id)?;
        let loaded = self
            .records
            .get_mut(id)
            .ok_or_else(|| SomaError::SessionNotFound(format!("extension not found: {id}")))?;
        if loaded.view.health == ExtensionHealth::Incompatible {
            let detail = loaded
                .view
                .diagnostic
                .clone()
                .unwrap_or_else(|| "extension is incompatible".to_string());
            return Err(SomaError::InvalidRequest(format!(
                "cannot restart incompatible extension '{id}': {detail}"
            )));
        }
        let Some(manifest) = loaded.manifest.clone() else {
            let detail = loaded
                .view
                .diagnostic
                .clone()
                .unwrap_or_else(|| "extension failed manifest validation".to_string());
            return Err(SomaError::InvalidRequest(format!(
                "cannot restart isolated extension '{id}': {detail}"
            )));
        };
        if manifest.mcp_servers.is_empty() {
            return Err(SomaError::InvalidRequest(format!(
                "extension '{id}' does not declare any mcp_servers"
            )));
        }

        self.enabled_state.insert(id.to_string(), true);
        save_enabled_state(&self.state_path, &self.enabled_state)?;

        let scope_id = Uuid::new_v4();
        loaded.view.enabled = true;
        loaded.view.health = ExtensionHealth::Active;
        loaded.view.diagnostic = None;
        loaded.view.mcp_runtime_status = Some(McpRuntimeStatus::Stopped);
        loaded.view.mcp_tools.clear();
        loaded.view.mcp_tools_count = 0;
        loaded.view.active_scope = Some(ExtensionScope {
            scope_id,
            enabled_at_ms: timestamp_ms,
            active_skills: loaded.view.skills_count,
            active_mcp_servers: loaded.view.mcp_servers_count,
        });

        Ok(ActiveMcpExtensionSpec {
            extension_id: id.to_string(),
            scope_id,
            source_dir: PathBuf::from(&loaded.view.source_dir),
            servers: manifest.mcp_servers,
            http_servers: manifest.http_mcp_servers,
        })
    }

    pub(crate) fn sync_mcp_runtime_views(
        &mut self,
        snapshots: &BTreeMap<String, McpExtensionRuntimeSnapshot>,
    ) {
        for (ext_id, loaded) in &mut self.records {
            if loaded.view.mcp_servers_count == 0 {
                loaded.view.mcp_runtime_status = None;
                loaded.view.mcp_tools.clear();
                loaded.view.mcp_tools_count = 0;
                continue;
            }
            if let Some(snap) = snapshots.get(ext_id) {
                loaded.view.mcp_runtime_status = Some(snap.status);
                loaded.view.mcp_tools = snap.tools.clone();
                loaded.view.mcp_tools_count = snap.tools.len();
                if snap.status == McpRuntimeStatus::Running
                    && loaded.view.health == ExtensionHealth::Active
                {
                    loaded.view.diagnostic = None;
                } else if let Some(diag) = &snap.diagnostic {
                    loaded.view.diagnostic = Some(diag.clone());
                }
            } else if loaded.view.health == ExtensionHealth::Degraded {
                loaded.view.mcp_runtime_status = Some(McpRuntimeStatus::Degraded);
                loaded.view.mcp_tools.clear();
                loaded.view.mcp_tools_count = 0;
            } else {
                loaded.view.mcp_runtime_status = Some(McpRuntimeStatus::Stopped);
                loaded.view.mcp_tools.clear();
                loaded.view.mcp_tools_count = 0;
            }
        }
    }

    #[must_use]
    pub(crate) fn record_view(&self, id: &str) -> Option<ExtensionRecordView> {
        self.records.get(id).map(|r| r.view.clone())
    }

    /// Installs a manifest JSON payload into `<dir>/<id>/soma-extension.json`.
    ///
    /// Incompatible or degraded manifests are isolated on disk and returned with their diagnostic
    /// rather than crashing the registry or sibling extensions.
    pub fn install(
        &mut self,
        req: InstallExtensionRequest,
    ) -> Result<ExtensionRecordView, SomaError> {
        let raw_id = req
            .manifest
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                SomaError::InvalidRequest(
                    "extension manifest must include string field 'id'".into(),
                )
            })?;
        validate_extension_id(raw_id)?;

        let ext_dir = self.dir.join(raw_id);
        fs::create_dir_all(&ext_dir).map_err(|err| SomaError::Io(err.to_string()))?;
        let manifest_path = ext_dir.join(MANIFEST_FILE_NAME);
        let serialized = serde_json::to_vec_pretty(&req.manifest)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        fs::write(&manifest_path, serialized).map_err(|err| SomaError::Io(err.to_string()))?;

        self.enabled_state.insert(raw_id.to_string(), req.enable);
        let loaded = load_single_extension(&ext_dir, raw_id, &self.enabled_state, req.timestamp_ms);
        if loaded.view.health == ExtensionHealth::Incompatible
            || loaded.view.health == ExtensionHealth::Degraded
        {
            self.enabled_state.insert(raw_id.to_string(), false);
        }
        save_enabled_state(&self.state_path, &self.enabled_state)?;
        let view = loaded.view.clone();
        self.records.insert(raw_id.to_string(), loaded);
        Ok(view)
    }

    /// Enables or disables an extension with scoped lifecycle setup/teardown.
    pub fn toggle(
        &mut self,
        id: &str,
        enabled: bool,
        timestamp_ms: u64,
    ) -> Result<ExtensionRecordView, SomaError> {
        validate_extension_id(id)?;
        let loaded = self
            .records
            .get_mut(id)
            .ok_or_else(|| SomaError::SessionNotFound(format!("extension not found: {id}")))?;

        if enabled
            && (loaded.view.health == ExtensionHealth::Incompatible
                || (loaded.view.health == ExtensionHealth::Degraded && loaded.manifest.is_none()))
        {
            let detail = loaded
                .view
                .diagnostic
                .clone()
                .unwrap_or_else(|| "extension failed contract validation".to_string());
            return Err(SomaError::InvalidRequest(format!(
                "cannot enable isolated extension '{id}': {detail}"
            )));
        }

        if !enabled && loaded.view.health == ExtensionHealth::Degraded && loaded.manifest.is_none()
        {
            self.enabled_state.insert(id.to_string(), false);
            save_enabled_state(&self.state_path, &self.enabled_state)?;
            loaded.view.enabled = false;
            loaded.view.active_scope = None;
            return Ok(loaded.view.clone());
        }

        self.enabled_state.insert(id.to_string(), enabled);
        save_enabled_state(&self.state_path, &self.enabled_state)?;

        loaded.view.enabled = enabled;
        if enabled {
            loaded.view.health = ExtensionHealth::Active;
            loaded.view.diagnostic = None;
            loaded.view.active_scope = Some(ExtensionScope {
                scope_id: Uuid::new_v4(),
                enabled_at_ms: timestamp_ms,
                active_skills: loaded.view.skills_count,
                active_mcp_servers: loaded.view.mcp_servers_count,
            });
        } else {
            loaded.view.health = ExtensionHealth::Disabled;
            loaded.view.active_scope = None;
            loaded.view.diagnostic = None;
            loaded.view.mcp_tools.clear();
            loaded.view.mcp_tools_count = 0;
            loaded.view.mcp_runtime_status =
                (loaded.view.mcp_servers_count > 0).then_some(McpRuntimeStatus::Stopped);
        }
        Ok(loaded.view.clone())
    }

    /// Removes an extension directory and tears down its active scope cleanly.
    pub fn remove(&mut self, id: &str) -> Result<ExtensionRecordView, SomaError> {
        validate_extension_id(id)?;
        let Some(mut removed) = self.records.remove(id) else {
            return Err(SomaError::SessionNotFound(format!(
                "extension not found: {id}"
            )));
        };
        removed.view.enabled = false;
        removed.view.health = ExtensionHealth::Disabled;
        removed.view.active_scope = None;

        self.enabled_state.remove(id);
        save_enabled_state(&self.state_path, &self.enabled_state)?;

        let ext_dir = self.dir.join(id);
        if ext_dir.exists() {
            fs::remove_dir_all(&ext_dir).map_err(|err| SomaError::Io(err.to_string()))?;
        }
        Ok(removed.view)
    }

    /// Returns deterministically sorted prompt fragments contributed by active extensions.
    ///
    /// Emitted strictly as `SegmentKind::Developer` with `TrustTier::Tool` so extensions can
    /// never impersonate core `System` instructions or `User` input.
    #[must_use]
    pub fn active_skill_fragments(&self) -> Vec<AttributedFragment> {
        let mut out = Vec::new();
        for (ext_id, loaded) in &self.records {
            if loaded.view.health != ExtensionHealth::Active || !loaded.view.enabled {
                continue;
            }
            let Some(manifest) = &loaded.manifest else {
                continue;
            };
            let mut skills = manifest.skills.clone();
            skills.sort_by(|a, b| a.id.cmp(&b.id));
            for skill in skills {
                if skill.prompt_fragment.trim().is_empty() {
                    continue;
                }
                let header = if let Some(hint) = skill.trigger_hint.as_deref()
                    && !hint.trim().is_empty()
                {
                    format!("[Extension Skill: {} | when: {}]", skill.title, hint.trim())
                } else {
                    format!("[Extension Skill: {}]", skill.title)
                };
                out.push(AttributedFragment {
                    id: format!("ext-{ext_id}-skill-{}", skill.id),
                    kind: SegmentKind::Developer,
                    trust_tier: TrustTier::Tool,
                    source: format!("extension:{ext_id}/{}", skill.id),
                    content: format!("{header}\n{}", skill.prompt_fragment.trim()),
                    token_estimate: None,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    tool_name: None,
                    attachments: Vec::new(),
                });
            }
        }
        out
    }
}

/// Validates an extension identifier (`1..=64` ASCII `[a-z0-9-_]`, forbidding `_state`).
pub fn validate_extension_id(id: &str) -> Result<(), SomaError> {
    if id.is_empty() || id.len() > 64 {
        return Err(SomaError::InvalidRequest(format!(
            "invalid extension id '{id}': length must be 1..=64"
        )));
    }
    if id == "_state" || id.starts_with('.') {
        return Err(SomaError::InvalidRequest(format!(
            "invalid extension id '{id}': reserved name"
        )));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(SomaError::InvalidRequest(format!(
            "invalid extension id '{id}': only lowercase ASCII letters, digits, '-', and '_' are allowed"
        )));
    }
    Ok(())
}

/// Validates a parsed extension manifest against Contract v1 without mutating state.
pub fn validate_manifest_v1(
    manifest: &ExtensionManifestV1,
) -> Result<(), (ExtensionHealth, String)> {
    if manifest.manifest_version != EXTENSION_CONTRACT_VERSION {
        return Err((
            ExtensionHealth::Incompatible,
            format!(
                "unsupported manifest_version {} (runtime supports v{})",
                manifest.manifest_version, EXTENSION_CONTRACT_VERSION
            ),
        ));
    }
    if let Err(err) = validate_extension_id(&manifest.id) {
        return Err((ExtensionHealth::Degraded, err.to_string()));
    }
    if manifest.name.trim().is_empty() {
        return Err((
            ExtensionHealth::Degraded,
            "manifest field 'name' must not be empty".to_string(),
        ));
    }
    if manifest.version.trim().is_empty() {
        return Err((
            ExtensionHealth::Degraded,
            "manifest field 'version' must not be empty".to_string(),
        ));
    }

    for cap in &manifest.required_capabilities {
        if FORBIDDEN_CAPABILITIES.contains(&cap.as_str()) {
            return Err((
                ExtensionHealth::Incompatible,
                format!(
                    "forbidden security-breaking capability requested: '{cap}' (extensions cannot bypass Soma invariants)"
                ),
            ));
        }
        if !SUPPORTED_EXTENSION_CAPABILITIES.contains(&cap.as_str())
            && !FROZEN_EXTENSION_CAPABILITIES.contains(&cap.as_str())
        {
            return Err((
                ExtensionHealth::Incompatible,
                format!(
                    "unsupported required capability: '{cap}' (supported: {})",
                    SUPPORTED_EXTENSION_CAPABILITIES.join(", ")
                ),
            ));
        }
    }

    let mut seen_skill_ids = BTreeSet::new();
    for skill in &manifest.skills {
        let skill_id = skill.id.trim();
        if skill_id.is_empty() || skill.title.trim().is_empty() {
            return Err((
                ExtensionHealth::Degraded,
                format!("extension skill '{}' has empty id or title", skill.id),
            ));
        }
        if crate::skills_discovery::contains_traversal_token(skill_id) {
            return Err((
                ExtensionHealth::Degraded,
                format!("extension skill id '{skill_id}' contains forbidden path traversal token"),
            ));
        }
        if !seen_skill_ids.insert(skill_id.to_string()) {
            return Err((
                ExtensionHealth::Degraded,
                format!("duplicate extension skill id '{skill_id}' in manifest"),
            ));
        }
        if skill.prompt_fragment.len() > DEFAULT_SKILL_BODY_ERROR_BYTES {
            return Err((
                ExtensionHealth::Degraded,
                format!(
                    "extension skill '{skill_id}' prompt_fragment is {} bytes (hard limit: {} bytes)",
                    skill.prompt_fragment.len(),
                    DEFAULT_SKILL_BODY_ERROR_BYTES
                ),
            ));
        }
    }

    let mut seen_servers = BTreeSet::new();
    for server in &manifest.mcp_servers {
        let srv_name = server.name.trim();
        let cmd = server.command.trim();
        if srv_name.is_empty() || cmd.is_empty() {
            return Err((
                ExtensionHealth::Degraded,
                format!("MCP server '{}' has empty name or command", server.name),
            ));
        }
        if srv_name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err((
                ExtensionHealth::Degraded,
                format!(
                    "MCP server '{}' name must not contain whitespace or control characters",
                    server.name
                ),
            ));
        }
        if !seen_servers.insert(srv_name.to_string()) {
            return Err((
                ExtensionHealth::Degraded,
                format!("duplicate MCP server name '{}' in manifest", server.name),
            ));
        }
        if cmd.chars().any(|c| SHELL_METACHARS.contains(&c)) {
            return Err((
                ExtensionHealth::Degraded,
                format!(
                    "MCP server '{}' command contains forbidden shell metacharacters",
                    server.name
                ),
            ));
        }
        if server.args.iter().any(|arg| arg.contains('\0')) {
            return Err((
                ExtensionHealth::Degraded,
                format!(
                    "MCP server '{}' arguments must not contain NUL bytes",
                    server.name
                ),
            ));
        }
    }

    for http_srv in &manifest.http_mcp_servers {
        let srv_name = http_srv.name.trim();
        let url_str = http_srv.url.trim();
        if srv_name.is_empty() || url_str.is_empty() {
            return Err((
                ExtensionHealth::Degraded,
                format!("HTTP MCP server '{}' has empty name or url", http_srv.name),
            ));
        }
        if !seen_servers.insert(srv_name.to_string()) {
            return Err((
                ExtensionHealth::Degraded,
                format!("duplicate MCP server name '{}' in manifest", http_srv.name),
            ));
        }
        if let Some(env_name) = http_srv.auth_env.as_deref()
            && let Err(err) = crate::config::validate_api_key_env_name(env_name)
        {
            return Err((
                ExtensionHealth::Degraded,
                format!(
                    "HTTP MCP server '{}' has invalid auth_env: {err}",
                    http_srv.name
                ),
            ));
        }
        if !(url_str.starts_with("http://") || url_str.starts_with("https://")) {
            return Err((
                ExtensionHealth::Degraded,
                format!(
                    "HTTP MCP server '{}' url must use http:// or https://",
                    http_srv.name
                ),
            ));
        }
    }

    for (idx, hook) in manifest.hooks.iter().enumerate() {
        let cmd = hook.command.trim();
        if cmd.is_empty() {
            return Err((
                ExtensionHealth::Degraded,
                format!("hook #{idx} has empty command"),
            ));
        }
        if cmd.contains('\0') || cmd.chars().any(|c| SHELL_METACHARS.contains(&c)) {
            return Err((
                ExtensionHealth::Degraded,
                format!("hook #{idx} command contains forbidden shell metacharacters or NUL byte"),
            ));
        }
        if hook.args.iter().any(|arg| arg.contains('\0')) {
            return Err((
                ExtensionHealth::Degraded,
                format!("hook #{idx} arguments must not contain NUL bytes"),
            ));
        }
        if let Some(pattern) = &hook.tool_pattern
            && pattern.contains('\0')
        {
            return Err((
                ExtensionHealth::Degraded,
                format!("hook #{idx} tool_pattern must not contain NUL bytes"),
            ));
        }
        for env_key in &hook.env_keys {
            let trimmed = env_key.trim();
            if crate::mcp_runtime::is_sensitive_env_key(trimmed) {
                return Err((
                    ExtensionHealth::Degraded,
                    format!("hook #{idx} requests forbidden sensitive env key '{trimmed}'"),
                ));
            }
        }
    }

    if let Err(diag) = validate_theme_tokens(&manifest.theme_tokens) {
        return Err((ExtensionHealth::Degraded, diag));
    }

    Ok(())
}

/// Statically lints a parsed v1 extension manifest using [`SkillLintLimits::default`].
#[must_use]
pub fn lint_extension_manifest_v1(manifest: &ExtensionManifestV1) -> Vec<SkillDiagnostic> {
    lint_extension_manifest_v1_with_limits(manifest, &SkillLintLimits::default())
}

/// Statically lints a parsed v1 extension manifest, surfacing manifest validation errors,
/// skill ID collisions, path traversal tokens, and HarnessTax prompt-volume diagnostics.
#[must_use]
pub fn lint_extension_manifest_v1_with_limits(
    manifest: &ExtensionManifestV1,
    limits: &SkillLintLimits,
) -> Vec<SkillDiagnostic> {
    let mut diagnostics = Vec::new();
    let manifest_path = PathBuf::from(format!("extension:{}/{MANIFEST_FILE_NAME}", manifest.id));

    if let Err((_health, message)) = validate_manifest_v1(manifest) {
        diagnostics.push(SkillDiagnostic {
            code: "invalid_manifest".to_string(),
            severity: SkillDiagnosticSeverity::Error,
            skill_name: None,
            path: manifest_path.clone(),
            message,
            byte_count: None,
        });
    }

    let mut seen_ids = BTreeSet::new();
    let mut total_bytes = 0usize;
    for skill in &manifest.skills {
        let skill_id = skill.id.trim();
        let skill_path = PathBuf::from(format!("extension:{}/skills/{skill_id}", manifest.id));
        if skill_id.is_empty() {
            diagnostics.push(SkillDiagnostic {
                code: "missing_frontmatter_name".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: skill_path.clone(),
                message: "extension skill entry has empty 'id'".to_string(),
                byte_count: None,
            });
        } else if crate::skills_discovery::contains_traversal_token(skill_id) {
            diagnostics.push(SkillDiagnostic {
                code: "path_traversal".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: Some(skill_id.to_string()),
                path: skill_path.clone(),
                message: format!(
                    "extension skill id '{skill_id}' contains forbidden path traversal token"
                ),
                byte_count: None,
            });
        } else if !seen_ids.insert(skill_id.to_string()) {
            diagnostics.push(SkillDiagnostic {
                code: "duplicate_skill_name".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: Some(skill_id.to_string()),
                path: skill_path.clone(),
                message: format!(
                    "duplicate skill id '{skill_id}' in extension '{}'",
                    manifest.id
                ),
                byte_count: None,
            });
        }

        if skill.title.trim().is_empty() {
            diagnostics.push(SkillDiagnostic {
                code: "missing_frontmatter_description".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: (!skill_id.is_empty()).then(|| skill_id.to_string()),
                path: skill_path.clone(),
                message: format!("extension skill '{skill_id}' has empty 'title'"),
                byte_count: None,
            });
        }

        let frag_bytes = skill.prompt_fragment.len();
        total_bytes = total_bytes.saturating_add(frag_bytes);
        if skill.prompt_fragment.trim().is_empty() {
            diagnostics.push(SkillDiagnostic {
                code: "empty_skill_body".to_string(),
                severity: SkillDiagnosticSeverity::Warning,
                skill_name: (!skill_id.is_empty()).then(|| skill_id.to_string()),
                path: skill_path.clone(),
                message: format!("extension skill '{skill_id}' prompt_fragment is empty"),
                byte_count: Some(frag_bytes),
            });
        } else if frag_bytes > limits.max_body_error_bytes {
            diagnostics.push(SkillDiagnostic {
                code: "prompt_body_oversize_error".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: (!skill_id.is_empty()).then(|| skill_id.to_string()),
                path: skill_path,
                message: format!(
                    "extension skill '{skill_id}' prompt_fragment is {frag_bytes} bytes (hard limit: {} bytes)",
                    limits.max_body_error_bytes
                ),
                byte_count: Some(frag_bytes),
            });
        } else if frag_bytes > limits.max_body_warn_bytes {
            diagnostics.push(SkillDiagnostic {
                code: "prompt_body_oversize_warn".to_string(),
                severity: SkillDiagnosticSeverity::Warning,
                skill_name: (!skill_id.is_empty()).then(|| skill_id.to_string()),
                path: skill_path,
                message: format!(
                    "extension skill '{skill_id}' prompt_fragment is {frag_bytes} bytes (warning threshold: {} bytes)",
                    limits.max_body_warn_bytes
                ),
                byte_count: Some(frag_bytes),
            });
        }
    }

    if total_bytes > limits.max_total_warn_bytes {
        diagnostics.push(SkillDiagnostic {
            code: "total_prompt_budget_exceeded".to_string(),
            severity: SkillDiagnosticSeverity::Warning,
            skill_name: None,
            path: manifest_path,
            message: format!(
                "extension '{}' combined skill prompt_fragments total {total_bytes} bytes (warning budget: {} bytes)",
                manifest.id, limits.max_total_warn_bytes
            ),
            byte_count: Some(total_bytes),
        });
    }

    diagnostics
}

/// Validates allowlisted `ui.theme.v1` CSS variable keys and safe color literal values.
pub fn validate_theme_tokens(tokens: &BTreeMap<String, String>) -> Result<(), String> {
    for (key, raw_val) in tokens {
        if !ALLOWED_THEME_TOKEN_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "disallowed theme token key '{key}' (allowed: {})",
                ALLOWED_THEME_TOKEN_KEYS.join(", ")
            ));
        }
        let val = raw_val.trim();
        if val.is_empty() || val.len() > MAX_THEME_TOKEN_VALUE_BYTES {
            return Err(format!(
                "theme token '{key}' value must be 1..={MAX_THEME_TOKEN_VALUE_BYTES} bytes"
            ));
        }
        let lower = val.to_ascii_lowercase();
        for banned in [
            "url(",
            "expression(",
            "@import",
            "var(",
            ";",
            "{",
            "}",
            "/*",
            "*/",
            "\n",
            "\r",
            "\0",
            "<",
            ">",
            "\"",
            "'",
            "\\",
        ] {
            if lower.contains(banned) {
                return Err(format!(
                    "theme token '{key}' contains forbidden pattern '{banned}'"
                ));
            }
        }
        if !is_safe_color_literal(val) {
            return Err(format!(
                "theme token '{key}' value '{val}' is not an allowed color literal"
            ));
        }
    }
    Ok(())
}

fn is_safe_color_literal(val: &str) -> bool {
    let trimmed = val.trim();
    if is_simple_color_literal(trimmed) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("light-dark(")
        && let Some(inner_lower) = rest.strip_suffix(')')
    {
        let offset = "light-dark(".len();
        let inner = &trimmed[offset..trimmed.len() - 1];
        if inner_lower.len() != inner.len() {
            return false;
        }
        if let Some((a, b)) = split_top_level_comma(inner) {
            return is_simple_color_literal(a.trim()) && is_simple_color_literal(b.trim());
        }
    }
    false
}

fn is_simple_color_literal(val: &str) -> bool {
    let trimmed = val.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["rgb(", "rgba(", "hsl(", "hsla("] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix(')')
        {
            return !inner.is_empty()
                && !inner.contains('(')
                && !inner.contains(')')
                && inner.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'.' | b'%' | b' ' | b',' | b'/' | b'+' | b'-')
                });
        }
    }
    false
}

fn split_top_level_comma(input: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut split_idx = None;
    for (idx, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                if split_idx.is_some() {
                    return None;
                }
                split_idx = Some(idx);
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    let idx = split_idx?;
    Some((&input[..idx], &input[idx + 1..]))
}

fn load_single_extension(
    ext_dir: &Path,
    fallback_id: &str,
    enabled_state: &BTreeMap<String, bool>,
    timestamp_ms: u64,
) -> LoadedExtension {
    let manifest_path = ext_dir.join(MANIFEST_FILE_NAME);
    let source_dir = ext_dir.display().to_string();
    let raw_bytes = match fs::read(&manifest_path) {
        Ok(b) => b,
        Err(err) => {
            return degraded_record(
                fallback_id,
                source_dir,
                format!("missing or unreadable {MANIFEST_FILE_NAME}: {err}"),
            );
        }
    };

    let manifest: ExtensionManifestV1 = match serde_json::from_slice(&raw_bytes) {
        Ok(m) => m,
        Err(err) => {
            return degraded_record(
                fallback_id,
                source_dir,
                format!("invalid manifest JSON: {err}"),
            );
        }
    };

    if manifest.manifest_version != EXTENSION_CONTRACT_VERSION {
        return LoadedExtension {
            view: ExtensionRecordView {
                id: manifest.id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                description: manifest.description.clone(),
                manifest_version: Some(manifest.manifest_version),
                enabled: false,
                health: ExtensionHealth::Incompatible,
                required_capabilities: manifest.required_capabilities.clone(),
                skills_count: manifest.skills.len(),
                mcp_servers_count: manifest.mcp_servers.len() + manifest.http_mcp_servers.len(),
                hooks_count: manifest.hooks.len(),
                mcp_runtime_status: (!manifest.mcp_servers.is_empty())
                    .then_some(McpRuntimeStatus::Stopped),
                mcp_tools_count: 0,
                mcp_tools: Vec::new(),
                theme_tokens: BTreeMap::new(),
                active_scope: None,
                diagnostic: Some(format!(
                    "unsupported manifest_version {} (runtime supports v{})",
                    manifest.manifest_version, EXTENSION_CONTRACT_VERSION
                )),
                source_dir,
            },
            manifest: None,
        };
    }

    if let Err((health, diag)) = validate_manifest_v1(&manifest) {
        return LoadedExtension {
            view: ExtensionRecordView {
                id: manifest.id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                description: manifest.description.clone(),
                manifest_version: Some(manifest.manifest_version),
                enabled: false,
                health,
                required_capabilities: manifest.required_capabilities.clone(),
                skills_count: manifest.skills.len(),
                mcp_servers_count: manifest.mcp_servers.len() + manifest.http_mcp_servers.len(),
                hooks_count: manifest.hooks.len(),
                mcp_runtime_status: (!manifest.mcp_servers.is_empty())
                    .then_some(McpRuntimeStatus::Degraded),
                mcp_tools_count: 0,
                mcp_tools: Vec::new(),
                theme_tokens: BTreeMap::new(),
                active_scope: None,
                diagnostic: Some(diag),
                source_dir,
            },
            manifest: None,
        };
    }

    let enabled = enabled_state.get(&manifest.id).copied().unwrap_or(false);
    let (health, active_scope) = if enabled {
        (
            ExtensionHealth::Active,
            Some(ExtensionScope {
                scope_id: Uuid::new_v4(),
                enabled_at_ms: timestamp_ms,
                active_skills: manifest.skills.len(),
                active_mcp_servers: manifest.mcp_servers.len(),
            }),
        )
    } else {
        (ExtensionHealth::Disabled, None)
    };
    let mcp_runtime_status =
        (!manifest.mcp_servers.is_empty()).then_some(McpRuntimeStatus::Stopped);
    let theme_tokens = manifest.theme_tokens.clone();

    LoadedExtension {
        view: ExtensionRecordView {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            manifest_version: Some(manifest.manifest_version),
            enabled,
            health,
            required_capabilities: manifest.required_capabilities.clone(),
            skills_count: manifest.skills.len(),
            mcp_servers_count: manifest.mcp_servers.len() + manifest.http_mcp_servers.len(),
            hooks_count: manifest.hooks.len(),
            mcp_runtime_status,
            mcp_tools_count: 0,
            mcp_tools: Vec::new(),
            theme_tokens,
            active_scope,
            diagnostic: None,
            source_dir,
        },
        manifest: Some(manifest),
    }
}

fn degraded_record(id: &str, source_dir: String, diagnostic: String) -> LoadedExtension {
    LoadedExtension {
        view: ExtensionRecordView {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.0.0".to_string(),
            description: String::new(),
            manifest_version: None,
            enabled: false,
            health: ExtensionHealth::Degraded,
            required_capabilities: Vec::new(),
            skills_count: 0,
            mcp_servers_count: 0,
            hooks_count: 0,
            mcp_runtime_status: None,
            mcp_tools_count: 0,
            mcp_tools: Vec::new(),
            theme_tokens: BTreeMap::new(),
            active_scope: None,
            diagnostic: Some(diagnostic),
            source_dir,
        },
        manifest: None,
    }
}

fn load_enabled_state(path: &Path) -> BTreeMap<String, bool> {
    let Ok(bytes) = fs::read(path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_enabled_state(path: &Path, state: &BTreeMap<String, bool>) -> Result<(), SomaError> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| SomaError::Serialization(err.to_string()))?;
    fs::write(path, bytes).map_err(|err| SomaError::Io(err.to_string()))
}
