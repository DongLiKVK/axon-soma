//! User-local choices only. Never replay grants from a project file, prompt or fork.
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use axon_protocol::sha256_hex;
use axon_session::SessionLedger;
use serde::{Deserialize, Serialize};

use super::{ActiveSession, SessionBridge};
use crate::{PermissionMode, SandboxProfile, SomaError};

pub(super) fn storage_dir(sessions: &Path) -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
    }
    .filter(|p| p.is_absolute())?;
    let base = base.canonicalize().unwrap_or(base);
    let sessions = sessions.canonicalize().ok()?;
    Some(
        base.join("Synoe/session-permissions/v1")
            .join(sha256_hex(sessions.as_os_str().as_encoded_bytes())),
    )
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedPermission {
    creation: String,
    root: PathBuf,
    mode: PermissionMode,
    pub(super) customized: bool,
}

impl SavedPermission {
    pub(super) fn workspace(&self) -> String {
        super::session_meta::normalize_workspace_display(&self.root)
    }

    pub(super) fn effective(&self, bridge: &SessionBridge) -> PermissionMode {
        if matches!(
            self.mode,
            PermissionMode::FullAuto | PermissionMode::AutoEdit
        ) && (self.root != bridge.workspace_root()
            || bridge
                .permission_dir
                .as_ref()
                .is_none_or(|d| d.starts_with(&self.root))
            || (self.mode == PermissionMode::FullAuto
                && bridge.ops.sandbox_profile() == SandboxProfile::Off))
        {
            return PermissionMode::SafeAuto;
        }
        self.mode
    }
}

fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = fs::File::create_new(&tmp)?;
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

impl SessionBridge {
    pub(super) fn refresh_scoped_permissions(
        &self,
        sessions: &mut std::collections::BTreeMap<String, ActiveSession>,
        workspace_changed: bool,
    ) {
        for (id, session) in sessions {
            let mode = match &session.saved_permission {
                _ if session.plan_state.restricts_mutations() => PermissionMode::PlanOnly,
                Some(saved) => saved.effective(self),
                None if session.permission_mode == PermissionMode::FullAuto
                    && (workspace_changed || self.ops.sandbox_profile() == SandboxProfile::Off) =>
                {
                    PermissionMode::SafeAuto
                }
                None => session.permission_mode,
            };
            if mode != session.permission_mode {
                session.permission_mode = mode;
                self.emit(crate::BridgeEvent::PermissionModeSwitched {
                    session_id: id.clone(),
                    permission_mode: mode,
                });
            }
        }
    }

    fn permission_path(&self, id: &str) -> Option<PathBuf> {
        Some(
            self.permission_dir
                .as_ref()?
                .join(format!("{}.json", sha256_hex(id.as_bytes()))),
        )
    }

    pub(super) fn clear_permission(&self, id: &str) -> Result<(), SomaError> {
        if let Some(path) = self.permission_path(id)
            && let Err(e) = fs::remove_file(path)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(SomaError::Io(format!("清除会话权限失败: {e}")));
        }
        Ok(())
    }

    pub(super) fn read_permission(&self, ledger: &SessionLedger) -> Option<SavedPermission> {
        let first = ledger.records().first()?;
        let path = self.permission_path(&first.session_id)?;
        let value = match fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Ok(bytes) => serde_json::from_slice::<SavedPermission>(&bytes).ok(),
            Err(_) => None,
        };
        // A damaged record may have been read-only. Do not grant writes on recovery.
        match value {
            Some(saved) if saved.creation != first.record_sha256 => None,
            Some(saved) if saved.root.is_absolute() => Some(saved),
            _ => Some(SavedPermission {
                creation: first.record_sha256.clone(),
                root: self.workspace_root(),
                mode: PermissionMode::PlanOnly,
                customized: true,
            }),
        }
    }

    // Call under the session write lock. Publish the new mode only after durable replacement.
    pub(super) fn save_permission(
        &self,
        active: &mut ActiveSession,
        mode: PermissionMode,
        customized: bool,
    ) -> Result<(), SomaError> {
        self.validate_permission_sandbox(mode)?;
        let first = active
            .ledger
            .records()
            .first()
            .ok_or_else(|| SomaError::Io("缺少会话创建记录".into()))?;
        let saved = SavedPermission {
            creation: first.record_sha256.clone(),
            root: self.workspace_root(),
            mode,
            customized,
        };
        if saved.effective(self) != mode {
            return Err(SomaError::InvalidRequest(
                "工作区包含用户权限目录，无法保存自动执行权限".into(),
            ));
        }
        let path = self
            .permission_path(&first.session_id)
            .ok_or_else(|| SomaError::Io("找不到本机用户权限目录".into()))?;
        let data =
            serde_json::to_vec(&saved).map_err(|e| SomaError::Serialization(e.to_string()))?;
        fs::create_dir_all(path.parent().expect("session permission directory"))
            .and_then(|()| replace(&path, &data))
            .map_err(|e| SomaError::Io(format!("保存会话权限失败: {e}")))?;
        active.saved_permission = Some(saved);
        active.permission_mode = mode;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BridgeConfig, CreateSessionRequest, ForkSessionRequest, InvokeToolRequest};
    use PermissionMode::{AskAll, AutoEdit, FullAuto, PlanOnly, SafeAuto};

    fn open(base: &Path, project: &str) -> SessionBridge {
        let mut bridge = SessionBridge::open_without_env_discovery(BridgeConfig {
            data_dir: base.join("data"),
            workspace_root: Some(base.join(project)),
            gateway: None,
            engine: None,
            budget_limits: Default::default(),
        })
        .unwrap();
        bridge.permission_dir = Some(base.join("user-state"));
        bridge
            .ops
            .configure_sandbox(SandboxProfile::WorkspaceStandard, false, Default::default());
        bridge
    }

    fn request(id: &str) -> CreateSessionRequest {
        CreateSessionRequest {
            session_id: id.into(),
            model_id: "m".into(),
            provider_id: "p".into(),
            timestamp_ms: 42,
        }
    }

    fn check(b: &SessionBridge, id: &str, mode: PermissionMode) {
        let listed = b
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.session_id == id)
            .unwrap();
        assert_eq!(listed.permission_mode, mode, "list {id}");
        let detail = b.resume_session(id).unwrap();
        assert_eq!(detail.summary.permission_mode, mode, "detail {id}");
        assert_eq!(
            listed.permission_customized,
            detail.summary.permission_customized
        );
    }

    #[test]
    fn independent_modes_survive_restart_without_changing_history_or_saving_job_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let b = open(dir.path(), "a");
        b.create_session(request("legacy")).unwrap();
        b.create_session_with_permission(request("initial"), FullAuto)
            .unwrap();
        b.create_session(request("manual")).unwrap();
        let original = fs::read(b.session_path("manual")).unwrap();
        b.set_permission_mode("manual", AutoEdit).unwrap();
        b.set_permission_mode("manual", AskAll).unwrap();
        b.set_runtime_permission_mode("manual", AutoEdit).unwrap();
        assert_eq!(fs::read(b.session_path("manual")).unwrap(), original);
        drop(b);
        let b = open(dir.path(), "a");
        check(&b, "legacy", SafeAuto);
        check(&b, "initial", FullAuto);
        check(&b, "manual", AskAll);
        assert!(
            b.resume_session("manual")
                .unwrap()
                .summary
                .permission_customized
        );
        b.set_permission_mode("initial", SafeAuto).unwrap();
        drop(b);
        check(&open(dir.path(), "a"), "initial", SafeAuto);
    }

    #[test]
    fn workspace_switch_and_disabled_sandbox_cannot_transfer_automatic_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let b = open(dir.path(), "a");
        b.create_session_with_permission(request("full"), FullAuto)
            .unwrap();
        b.create_session_with_permission(request("edit"), AutoEdit)
            .unwrap();
        drop(b);
        let b = open(dir.path(), "b");
        check(&b, "full", SafeAuto);
        check(&b, "edit", SafeAuto);
        b.set_workspace_root(dir.path().join("a")).unwrap();
        check(&b, "full", FullAuto);
        check(&b, "edit", AutoEdit);
        b.set_workspace_root(dir.path().join("b")).unwrap();
        check(&b, "full", SafeAuto);
        b.set_permission_mode("full", AskAll).unwrap();
        b.set_workspace_root(dir.path().join("a")).unwrap();
        check(&b, "full", AskAll);
        b.set_permission_mode("full", FullAuto).unwrap();
        drop(b);
        let b = open(dir.path(), "a");
        b.ops
            .configure_sandbox(SandboxProfile::Off, false, Default::default());
        check(&b, "full", SafeAuto);
        assert!(b.set_permission_mode("full", FullAuto).is_err());
    }

    #[test]
    fn forks_and_reused_ids_do_not_restore_full_auto() {
        let dir = tempfile::tempdir().unwrap();
        let b = open(dir.path(), "a");
        b.create_session_with_permission(request("parent"), FullAuto)
            .unwrap();
        b.fork_session(
            "parent",
            ForkSessionRequest {
                new_session_id: "fork".into(),
                target_turn: 0,
                timestamp_ms: 43,
            },
        )
        .unwrap();
        let path = b.permission_path("parent").unwrap();
        let stale = fs::read(&path).unwrap();
        b.delete_empty_session("parent").unwrap();
        assert!(!path.exists());
        let mut next = request("parent");
        next.timestamp_ms += 1;
        b.create_session(next).unwrap();
        fs::write(path, stale).unwrap();
        drop(b);
        let b = open(dir.path(), "a");
        check(&b, "parent", SafeAuto);
        check(&b, "fork", SafeAuto);
    }

    #[test]
    fn unreadable_or_unwritable_choice_never_reports_a_successful_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let b = open(dir.path(), "a");
        b.create_session(request("s")).unwrap();
        let path = b.permission_path("s").unwrap();
        fs::create_dir_all(&path).unwrap();
        assert!(b.set_permission_mode("s", FullAuto).is_err());
        check(&b, "s", SafeAuto);
        fs::remove_dir(&path).unwrap();
        fs::write(path, b"{").unwrap();
        drop(b);
        let b = open(dir.path(), "a");
        check(&b, "s", PlanOnly);
        b.set_permission_mode("s", AskAll).unwrap();
        drop(b);
        check(&open(dir.path(), "a"), "s", AskAll);
    }

    #[tokio::test]
    async fn entering_planning_replaces_an_earlier_automatic_choice() {
        let dir = tempfile::tempdir().unwrap();
        let b = open(dir.path(), "a");
        b.create_session_with_permission(request("s"), FullAuto)
            .unwrap();
        b.invoke_tool_async(
            "s",
            InvokeToolRequest {
                tool_name: "enter_plan_mode".into(),
                arguments: serde_json::json!({}),
                timestamp_ms: 43,
            },
        )
        .await
        .unwrap();
        assert!(b.set_permission_mode("s", FullAuto).is_err());
        assert!(b.set_permission_mode("s", AutoEdit).is_err());
        drop(b);
        check(&open(dir.path(), "a"), "s", PlanOnly);
    }
}
