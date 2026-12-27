//! Extension management methods extracted from `bridge/approvals.rs` (W4-B3).

use super::SessionBridge;
use crate::{
    BridgeEvent, ExtensionRecordView, ExtensionsOverview, InstallExtensionRequest, SomaError,
    ToggleExtensionRequest,
};

impl SessionBridge {
    /// Returns the contract version, supported capabilities, and all loaded extensions.
    #[must_use]
    pub fn extensions_overview(&self) -> ExtensionsOverview {
        self.extensions.read().overview()
    }

    /// Returns active OS PIDs for an extension's live MCP subprocesses.
    #[must_use]
    pub fn extension_mcp_pids(&self, id: &str) -> Vec<u32> {
        self.mcp.extension_pids(id)
    }

    /// Installs a declarative v1 extension manifest (isolating invalid/incompatible entries).
    pub fn install_extension(
        &self,
        req: InstallExtensionRequest,
    ) -> Result<ExtensionRecordView, SomaError> {
        let initial = self.extensions.write().install(req)?;
        self.reconcile_mcp_runtime();
        let view = self
            .extensions
            .read()
            .record_view(&initial.id)
            .unwrap_or(initial);
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: view.enabled,
            status: format!("{:?}", view.health).to_ascii_lowercase(),
        });
        Ok(view)
    }

    /// Reloads all extensions from disk with single-point fault isolation and MCP reconciliation.
    pub fn reload_extensions(&self) -> ExtensionsOverview {
        let _ = self.extensions.write().reload();
        self.reconcile_mcp_runtime();
        let overview = self.extensions.read().overview();
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: "*".to_string(),
            enabled: true,
            status: "reloaded".to_string(),
        });
        overview
    }

    /// Enables or disables a loaded extension, allocating or tearing down its scope and MCP servers cleanly.
    pub fn toggle_extension(
        &self,
        id: &str,
        req: ToggleExtensionRequest,
    ) -> Result<ExtensionRecordView, SomaError> {
        let initial = self
            .extensions
            .write()
            .toggle(id, req.enabled, req.timestamp_ms)?;
        self.reconcile_mcp_runtime();
        let view = self
            .extensions
            .read()
            .record_view(&initial.id)
            .unwrap_or(initial);
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: view.enabled,
            status: format!("{:?}", view.health).to_ascii_lowercase(),
        });
        Ok(view)
    }

    /// Restarts a single extension's MCP subprocesses and refreshes its discovered tool catalog.
    pub fn restart_extension(
        &self,
        id: &str,
        timestamp_ms: u64,
    ) -> Result<ExtensionRecordView, SomaError> {
        let _spec = self.extensions.write().prepare_restart(id, timestamp_ms)?;
        self.mcp.shutdown_extension(id);
        self.reconcile_mcp_runtime();
        let view = self
            .extensions
            .read()
            .record_view(id)
            .ok_or_else(|| SomaError::SessionNotFound(format!("extension not found: {id}")))?;
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: view.enabled,
            status: format!("{:?}", view.health).to_ascii_lowercase(),
        });
        Ok(view)
    }

    /// Removes an extension and tears down its active scope and MCP subprocesses.
    pub fn remove_extension(&self, id: &str) -> Result<ExtensionRecordView, SomaError> {
        crate::validate_extension_id(id)?;
        if self.extensions.read().record_view(id).is_some() {
            // Stop child processes first so Windows releases current_dir handles before removal.
            self.mcp.shutdown_extension(id);
        }
        let view = self.extensions.write().remove(id)?;
        self.reconcile_mcp_runtime();
        self.emit(BridgeEvent::ExtensionStateChanged {
            session_id: "*".to_string(),
            extension_id: view.id.clone(),
            enabled: false,
            status: "removed".to_string(),
        });
        Ok(view)
    }

    pub(super) fn reconcile_mcp_runtime(&self) {
        let desired = self.extensions.read().active_mcp_specs();
        let failures = self.mcp.reconcile(&desired);
        let snapshots = self.mcp.runtime_snapshots();

        let mut degraded_events = Vec::new();
        {
            let mut reg = self.extensions.write();
            for (ext_id, diag) in failures {
                if let Some(view) = reg.mark_runtime_degraded(&ext_id, diag) {
                    degraded_events.push(view);
                }
            }
            reg.sync_mcp_runtime_views(&snapshots);
        }

        for view in degraded_events {
            self.emit(BridgeEvent::ExtensionStateChanged {
                session_id: "*".to_string(),
                extension_id: view.id,
                enabled: view.enabled,
                status: format!("{:?}", view.health).to_ascii_lowercase(),
            });
        }
    }

    pub(super) fn handle_mcp_degraded(&self, ext_id: &str, diagnostic: String) {
        let degraded = {
            let mut reg = self.extensions.write();
            let view = reg.mark_runtime_degraded(ext_id, diagnostic);
            reg.sync_mcp_runtime_views(&self.mcp.runtime_snapshots());
            view
        };
        if let Some(view) = degraded {
            self.emit(BridgeEvent::ExtensionStateChanged {
                session_id: "*".to_string(),
                extension_id: view.id,
                enabled: view.enabled,
                status: format!("{:?}", view.health).to_ascii_lowercase(),
            });
        }
    }
}
