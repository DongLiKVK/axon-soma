#[cfg(target_os = "linux")]
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use crate::DesktopError;

#[allow(dead_code)]
pub(crate) const SERVICE_ATTR: &str = "axon-soma-vault";

/// Ensures a POSIX file mode restricts access strictly to the owner (`0600`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn assert_owner_only_mode(mode: u32) -> Result<(), DesktopError> {
    if mode & 0o077 != 0 {
        return Err(DesktopError::InvalidRequest(format!(
            "vault metadata file permissions {:04o} are too broad; expected owner-only 0600",
            mode & 0o777
        )));
    }
    Ok(())
}

/// Builds arguments for `secret-tool store` (secret is always piped over stdin).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn build_store_args(provider_id: &str) -> Vec<String> {
    let lbl = format!("Axon Soma API Key ({provider_id})");
    [
        "store",
        "--label",
        &lbl,
        "service",
        SERVICE_ATTR,
        "account",
        provider_id,
    ]
    .map(Into::into)
    .into()
}

/// Builds arguments for `secret-tool lookup`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn build_lookup_args(provider_id: &str) -> Vec<String> {
    ["lookup", "service", SERVICE_ATTR, "account", provider_id]
        .map(Into::into)
        .into()
}

/// Builds arguments for `secret-tool clear`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn build_clear_args(provider_id: &str) -> Vec<String> {
    ["clear", "service", SERVICE_ATTR, "account", provider_id]
        .map(Into::into)
        .into()
}

#[cfg(target_os = "linux")]
fn index_path(vault_path: &Path) -> PathBuf {
    vault_path.with_extension("secret-index.json")
}

#[cfg(target_os = "linux")]
pub(super) fn availability() -> (bool, Option<String>) {
    let has_bin = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join("secret-tool").is_file()))
        .unwrap_or(false);
    if !has_bin {
        return (
            false,
            Some("secret-tool not found in PATH; install libsecret-tools".into()),
        );
    }
    let has_dbus = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if !has_dbus {
        return (
            false,
            Some("DBUS_SESSION_BUS_ADDRESS unset; Secret Service needs D-Bus".into()),
        );
    }
    (true, None)
}

#[cfg(target_os = "linux")]
fn ensure_available() -> Result<(), DesktopError> {
    let (ok, diag) = availability();
    if ok {
        Ok(())
    } else {
        Err(DesktopError::InvalidRequest(diag.unwrap_or_else(|| {
            "Linux Secret Service is unavailable".into()
        })))
    }
}

#[cfg(target_os = "linux")]
fn read_index(path: &Path) -> Result<BTreeSet<String>, DesktopError> {
    use std::os::unix::fs::PermissionsExt;
    let idx = index_path(path);
    if !idx.exists() {
        return Ok(BTreeSet::new());
    }
    let meta = std::fs::metadata(&idx).map_err(|e| DesktopError::Io(e.to_string()))?;
    assert_owner_only_mode(meta.permissions().mode())?;
    let raw = std::fs::read_to_string(&idx).map_err(|e| DesktopError::Io(e.to_string()))?;
    serde_json::from_str::<Vec<String>>(&raw)
        .map(|v| v.into_iter().collect())
        .map_err(|e| DesktopError::Io(e.to_string()))
}

#[cfg(target_os = "linux")]
fn write_index(path: &Path, providers: &BTreeSet<String>) -> Result<(), DesktopError> {
    use std::os::unix::fs::PermissionsExt;
    let idx = index_path(path);
    if let Some(p) = idx.parent()
        && !p.as_os_str().is_empty()
    {
        std::fs::create_dir_all(p).map_err(|e| DesktopError::Io(e.to_string()))?;
    }
    let bytes = serde_json::to_vec_pretty(&providers.iter().collect::<Vec<_>>())
        .map_err(|e| DesktopError::Io(e.to_string()))?;
    std::fs::write(&idx, bytes).map_err(|e| DesktopError::Io(e.to_string()))?;
    std::fs::set_permissions(&idx, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| DesktopError::Io(e.to_string()))
}

#[cfg(target_os = "linux")]
pub(super) fn list_saved_providers(path: &Path) -> Vec<String> {
    read_index(path)
        .map(|s| s.into_iter().collect())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub(super) fn save_secret(
    path: &Path,
    key_id: &str,
    secret: &str,
) -> Result<Vec<String>, DesktopError> {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    ensure_available()?;
    let mut child = Command::new("secret-tool")
        .args(build_store_args(key_id))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DesktopError::Io(format!("spawn secret-tool: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(secret.as_bytes())
            .map_err(|e| DesktopError::Io(e.to_string()))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| DesktopError::Io(e.to_string()))?;
    if !out.status.success() {
        return Err(DesktopError::Io(format!(
            "secret-tool store failed ({:?})",
            out.status.code()
        )));
    }
    let mut providers = read_index(path)?;
    providers.insert(key_id.to_string());
    write_index(path, &providers)?;
    Ok(providers.into_iter().collect())
}

#[cfg(target_os = "linux")]
pub(super) fn load_secret(_path: &Path, key_id: &str) -> Result<Option<String>, DesktopError> {
    ensure_available()?;
    let out = std::process::Command::new("secret-tool")
        .args(build_lookup_args(key_id))
        .output()
        .map_err(|e| DesktopError::Io(format!("secret-tool lookup: {e}")))?;
    if !out.status.success() {
        return Ok(None);
    }
    let raw = String::from_utf8(out.stdout)
        .map_err(|_| DesktopError::Io("secret-tool returned non-UTF-8 secret".into()))?;
    let trimmed = raw.strip_suffix('\n').unwrap_or(&raw);
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

#[cfg(target_os = "linux")]
pub(super) fn delete_secret(path: &Path, key_id: &str) -> Result<Vec<String>, DesktopError> {
    ensure_available()?;
    let out = std::process::Command::new("secret-tool")
        .args(build_clear_args(key_id))
        .output()
        .map_err(|e| DesktopError::Io(format!("secret-tool clear: {e}")))?;
    if !out.status.success() {
        return Err(DesktopError::Io(format!(
            "secret-tool clear failed ({:?})",
            out.status.code()
        )));
    }
    let mut providers = read_index(path)?;
    providers.remove(key_id);
    if index_path(path).exists() || !providers.is_empty() {
        write_index(path, &providers)?;
    }
    Ok(providers.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assert_owner_only_mode_enforces_0600() {
        for ok in [0o600, 0o400, 0o100600] {
            assert!(assert_owner_only_mode(ok).is_ok());
        }
        for bad in [0o644, 0o640, 0o604, 0o777, 0o100666] {
            assert!(assert_owner_only_mode(bad).is_err());
        }
    }

    #[test]
    fn secret_tool_args_never_embed_secret_values() {
        let s = build_store_args("deepseek");
        assert_eq!(
            s,
            [
                "store",
                "--label",
                "Axon Soma API Key (deepseek)",
                "service",
                SERVICE_ATTR,
                "account",
                "deepseek"
            ]
        );
        assert_eq!(
            build_lookup_args("deepseek"),
            ["lookup", "service", SERVICE_ATTR, "account", "deepseek"]
        );
        assert_eq!(
            build_clear_args("deepseek"),
            ["clear", "service", SERVICE_ATTR, "account", "deepseek"]
        );
    }
}
