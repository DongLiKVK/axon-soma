//! Host-trusted local service registry and project authorization bindings.
//!
//! Only loaded from host-owned configuration; never constructed from delivery manifests
//! and never reads `~/.codex`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::MasterError;
use crate::synoe_master::validation::validate_ref_id;

/// Host-trusted stdio MCP endpoint configuration loaded strictly from local host config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceEndpointConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
    pub work_dir: PathBuf,
    #[serde(default)]
    pub read_only_hint: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Host-trusted single-line UTF-8 JSON subprocess configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineJsonServiceConfig {
    pub service_id: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
    pub work_dir: PathBuf,
    #[serde(default = "default_line_timeout_ms")]
    pub timeout_ms: u64,
}

const fn default_line_timeout_ms() -> u64 {
    15_000
}

/// Host-authorized single-project repository binding and allowlisted reference IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectAuthBinding {
    pub repo_root: PathBuf,
    pub baseline_commit: String,
    #[serde(default)]
    pub allowed_context_ids: BTreeSet<String>,
    #[serde(default)]
    pub allowed_write_ids: BTreeSet<String>,
    #[serde(default)]
    pub has_return_channel: bool,
    #[serde(default)]
    pub governance_handoff: Option<LineJsonServiceConfig>,
    #[serde(default)]
    pub handoff_watch_root: Option<PathBuf>,
    #[serde(default)]
    pub observation_dir: Option<PathBuf>,
}

/// Registry of host-trusted local service mappings and project authorizations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedServiceRegistry {
    pub owner_id: String,
    #[serde(default)]
    pub governance_mcp: Option<ServiceEndpointConfig>,
    #[serde(default)]
    pub governance_handoff: Option<LineJsonServiceConfig>,
    #[serde(default)]
    pub axon_mcp: Option<ServiceEndpointConfig>,
    #[serde(default)]
    pub ortu: Option<LineJsonServiceConfig>,
    #[serde(default)]
    pub lydi: Option<LineJsonServiceConfig>,
    #[serde(default)]
    pub enra: Option<LineJsonServiceConfig>,
    #[serde(default)]
    pub cote: Option<LineJsonServiceConfig>,
    #[serde(default)]
    pub authorized_projects: BTreeMap<String, ProjectAuthBinding>,
    #[serde(default)]
    pub ref_catalog: BTreeMap<String, String>,
    #[serde(default)]
    pub independent_review_signers: BTreeSet<String>,
    #[serde(default)]
    pub trusted_meter_sources: BTreeSet<String>,
}

impl Default for TrustedServiceRegistry {
    fn default() -> Self {
        Self {
            owner_id: "soma-master-local".to_string(),
            governance_mcp: None,
            governance_handoff: None,
            axon_mcp: None,
            ortu: None,
            lydi: None,
            enra: None,
            cote: None,
            authorized_projects: BTreeMap::new(),
            ref_catalog: BTreeMap::new(),
            independent_review_signers: BTreeSet::new(),
            trusted_meter_sources: BTreeSet::new(),
        }
    }
}

impl TrustedServiceRegistry {
    /// Loads and strictly validates a host-trusted registry JSON file.
    pub fn load_from_host_json_file(path: &Path) -> Result<Self, MasterError> {
        if path
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains(".codex")
        {
            return Err(MasterError::Unauthorized(
                "reading .codex configuration is forbidden".to_string(),
            ));
        }
        let raw = fs::read_to_string(path).map_err(|e| MasterError::Io(e.to_string()))?;
        let parsed = parse_strict_json(&raw)?;
        let registry: Self = serde_json::from_value(parsed)
            .map_err(|e| MasterError::Serialization(e.to_string()))?;
        if registry.owner_id.trim().is_empty() {
            return Err(MasterError::InvalidInput(
                "registry owner_id must not be empty".to_string(),
            ));
        }
        for ref_id in registry.ref_catalog.keys() {
            validate_ref_id(ref_id)?;
        }
        Ok(registry)
    }

    /// Returns the list of unconfigured local service integrations.
    #[must_use]
    pub fn missing_integrations(&self) -> Vec<String> {
        let mut missing = Vec::new();
        let has_handoff = self.governance_handoff.is_some()
            || self
                .authorized_projects
                .values()
                .any(|p| p.governance_handoff.is_some());
        for (name, present) in [
            ("governance_mcp", self.governance_mcp.is_some()),
            ("governance_handoff", has_handoff),
            ("axon_mcp", self.axon_mcp.is_some()),
            ("ortu", self.ortu.is_some()),
            ("lydi", self.lydi.is_some()),
            ("enra", self.enra.is_some()),
            ("cote", self.cote.is_some()),
        ] {
            if !present {
                missing.push(name.to_string());
            }
        }
        missing
    }

    /// Resolves the `governance_handoff` subprocess config for a specific project (or global).
    #[must_use]
    pub fn handoff_for_project(&self, project: &str) -> Option<&LineJsonServiceConfig> {
        self.authorized_projects
            .get(project)
            .and_then(|p| p.governance_handoff.as_ref())
            .or(self.governance_handoff.as_ref())
    }

    /// Resolves a host-locked reference ID after rejecting path/URL/command characters.
    pub fn resolve_ref(&self, ref_id: &str) -> Result<&str, MasterError> {
        validate_ref_id(ref_id)?;
        self.ref_catalog
            .get(ref_id)
            .map(String::as_str)
            .ok_or_else(|| {
                MasterError::Unauthorized(format!("unknown host-locked ref_id: {ref_id}"))
            })
    }

    /// Checks whether an external delivery project has an authorized return channel.
    #[must_use]
    pub fn has_return_channel(&self, project: &str) -> bool {
        self.authorized_projects
            .get(project)
            .is_some_and(|p| p.has_return_channel)
    }
}
