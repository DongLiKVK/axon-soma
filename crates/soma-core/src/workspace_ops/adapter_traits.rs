use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use axon_ops_adapter::{
    CapabilityProbe, ExecutorPolicy, LoadedToolSchema, OpsCapabilities, OpsError, OpsTransportKind,
    ResultHandle, ResultStore, RuleBasedExecutorPolicy, SchemaLoader, ToolDirectory,
    ToolDirectoryEntry, WorkspacePermissionRules, reject_legacy_ops_api,
};
use axon_protocol::{
    ExecDecision, ProtocolVersion, ToolAccessMode, ToolCallRequest, ToolSchema, sha256_hex,
};
use parking_lot::RwLock;

use crate::SomaError;
use crate::text_match::{CodeSymbol, SymbolKind, extract_symbols};

use super::path_guard::resolve_safe_path;
use super::symbols::collect_symbols_in_path;
use super::tool_catalog::{build_builtin_tools, score_tool_directory_entry, tokenize_tool_query};
use super::truncation::floor_char_boundary;
use super::types::{LocalWorkspaceOps, MAX_SYMBOLS_LIMIT};

impl LocalWorkspaceOps {
    /// Opens a sandboxed ops provider rooted at `workspace_root`.
    pub fn new(workspace_root: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&workspace_root).map_err(|err| SomaError::Io(err.to_string()))?;
        let canonical = fs::canonicalize(&workspace_root)
            .map_err(|err| SomaError::Io(format!("canonicalize workspace root: {err}")))?;
        let (tools, directory) = build_builtin_tools();
        Ok(Self {
            workspace_root: RwLock::new(canonical),
            policy: RwLock::new(RuleBasedExecutorPolicy::default()),
            tools,
            directory,
            store: RwLock::new(HashMap::new()),
            sandbox_profile: RwLock::new(crate::sandbox::SandboxProfile::default()),
            sandbox_fail_closed: RwLock::new(true),
            managed_sandbox: RwLock::new(crate::sandbox::ManagedSandboxConfig::from_env()),
        })
    }

    /// Configures active sandbox profile, fail-closed policy, and managed kernel backend settings.
    pub fn configure_sandbox(
        &self,
        profile: crate::sandbox::SandboxProfile,
        fail_closed: bool,
        managed: crate::sandbox::ManagedSandboxConfig,
    ) {
        *self.sandbox_profile.write() = profile;
        *self.sandbox_fail_closed.write() = fail_closed;
        *self.managed_sandbox.write() = managed;
    }

    /// Returns the currently configured sandbox profile.
    #[must_use]
    pub fn sandbox_profile(&self) -> crate::sandbox::SandboxProfile {
        *self.sandbox_profile.read()
    }

    /// Returns whether fail-closed kernel enforcement is enabled.
    #[must_use]
    pub fn sandbox_fail_closed(&self) -> bool {
        *self.sandbox_fail_closed.read()
    }

    /// Returns a clone of the active managed sandbox configuration.
    #[must_use]
    pub fn managed_sandbox_config(&self) -> crate::sandbox::ManagedSandboxConfig {
        self.managed_sandbox.read().clone()
    }

    /// Replaces the active workspace permission rules on the policy evaluator.
    pub fn apply_workspace_rules(&self, rules: WorkspacePermissionRules) {
        self.policy.write().apply_workspace_rules(rules);
    }

    /// Returns a clone of the active workspace permission rules.
    #[must_use]
    pub fn workspace_rules(&self) -> WorkspacePermissionRules {
        self.policy.read().workspace_rules().clone()
    }

    /// Returns the canonical active workspace root path.
    #[must_use]
    pub fn workspace_root(&self) -> PathBuf {
        self.workspace_root.read().clone()
    }

    /// Changes the active sandboxed workspace root after verifying it exists and is a directory.
    pub fn set_workspace_root(&self, new_root: PathBuf) -> Result<PathBuf, SomaError> {
        if !new_root.is_dir() {
            return Err(SomaError::InvalidRequest(format!(
                "workspace root does not exist or is not a directory: {}",
                new_root.display()
            )));
        }
        let canonical = fs::canonicalize(&new_root)
            .map_err(|err| SomaError::Io(format!("canonicalize workspace root: {err}")))?;
        *self.workspace_root.write() = canonical.clone();
        Ok(canonical)
    }

    /// Returns the authoritative [`ToolAccessMode`] for a built-in tool, rejecting unknown/legacy names.
    pub fn lookup_access_mode(&self, tool_name: &str) -> Result<ToolAccessMode, SomaError> {
        reject_legacy_ops_api(tool_name)
            .map_err(|err| SomaError::InvalidRequest(err.to_string()))?;
        self.tools
            .get(tool_name)
            .map(|loaded| loaded.schema.access_mode)
            .ok_or_else(|| {
                SomaError::InvalidRequest(format!("unknown workspace tool: {tool_name}"))
            })
    }

    /// Returns schemas for all built-in tools (used for live LLM tool calling).
    #[must_use]
    pub fn all_schemas(&self) -> Vec<ToolSchema> {
        self.tools.values().map(|t| t.schema.clone()).collect()
    }

    /// Extracts code symbols from a single workspace file.
    pub fn index_file_symbols(&self, rel_path: &str) -> Result<Vec<CodeSymbol>, SomaError> {
        let root = self.workspace_root();
        let target = resolve_safe_path(&root, rel_path, false)?;
        if !target.is_file() {
            return Err(SomaError::InvalidRequest(format!(
                "symbol index target is not a file: {rel_path}"
            )));
        }
        let content = fs::read_to_string(&target)
            .map_err(|err| SomaError::Io(format!("read '{rel_path}' failed: {err}")))?;
        Ok(extract_symbols(rel_path, &content))
    }

    /// Queries code symbols inside a workspace file or directory with optional name/kind filters.
    pub fn query_symbols(
        &self,
        rel_path: &str,
        query: Option<&str>,
        kind: Option<SymbolKind>,
        max_symbols: usize,
    ) -> Result<Vec<(String, CodeSymbol)>, SomaError> {
        let root = self.workspace_root();
        let cap = max_symbols.clamp(1, MAX_SYMBOLS_LIMIT);
        let (items, _) =
            collect_symbols_in_path(&root, rel_path, query, kind, None, None, true, cap)?;
        Ok(items)
    }
}

impl ToolDirectory for LocalWorkspaceOps {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Ok(self.directory.clone())
    }

    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let tokens = tokenize_tool_query(query);
        if tokens.is_empty() {
            return Ok(self.directory.clone());
        }
        let mut scored: Vec<(u32, ToolDirectoryEntry)> = self
            .directory
            .iter()
            .filter_map(|entry| {
                let score = score_tool_directory_entry(entry, &tokens);
                (score > 0).then(|| (score, entry.clone()))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        Ok(scored.into_iter().map(|(_, entry)| entry).collect())
    }
}

impl SchemaLoader for LocalWorkspaceOps {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        let mut out = Vec::new();
        for name in names {
            reject_legacy_ops_api(name)?;
            if let Some(loaded) = self.tools.get(name) {
                out.push(loaded.clone());
            } else {
                return Err(OpsError::UnknownTool(name.clone()));
            }
        }
        Ok(out)
    }
}

impl ExecutorPolicy for LocalWorkspaceOps {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        self.evaluate_policy_internal(call, None)
    }
}

impl ResultStore for LocalWorkspaceOps {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError> {
        let sha = sha256_hex(payload.as_bytes());
        let id = format!("res_{}", sha.get(..16).unwrap_or(&sha));
        let byte_len = payload.len();
        self.store.write().insert(id.clone(), payload);
        Ok(ResultHandle {
            id,
            byte_len,
            sha256: sha,
        })
    }

    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError> {
        let guard = self.store.read();
        let data = guard
            .get(&handle.id)
            .ok_or_else(|| OpsError::ResultNotFound(handle.id.clone()))?;
        let start = floor_char_boundary(data, offset);
        let end = floor_char_boundary(data, start.saturating_add(limit));
        Ok(data[start..end].to_string())
    }

    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError> {
        let guard = self.store.read();
        let data = guard
            .get(&handle.id)
            .ok_or_else(|| OpsError::ResultNotFound(handle.id.clone()))?;
        let end = floor_char_boundary(data, max_bytes);
        Ok(data[..end].to_string())
    }
}

impl CapabilityProbe for LocalWorkspaceOps {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: "local-workspace-ops".to_string(),
            transport: OpsTransportKind::LocalWorkspace,
            protocol_version: ProtocolVersion::CURRENT,
            supports_result_offload: true,
            max_concurrency: 1,
        })
    }
}
