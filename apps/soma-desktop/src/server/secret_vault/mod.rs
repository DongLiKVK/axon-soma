mod linux_secret;
mod local_discovery;
mod macos_keychain;
mod windows_dpapi;
#[cfg(target_os = "windows")]
mod windows_dpapi_cs;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::DesktopError;

pub(crate) const VAULT_FILE_NAME: &str = "key-vault.dpapi.json";
const MAX_PROVIDER_ID_LEN: usize = 128;

#[allow(unused_imports)]
pub(super) use local_discovery::{
    DiscoveredLocalService, LocalDiscoveryResponse, discover_local_models,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct VaultStatusResponse {
    pub ok: bool,
    pub supported: bool,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    pub saved_providers: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct VaultDeleteRequest {
    pub provider_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct VaultDeleteResponse {
    pub ok: bool,
    pub provider_id: String,
    pub saved_providers: Vec<String>,
}

pub(super) fn vault_backend() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows_dpapi"
    } else if cfg!(target_os = "macos") {
        "macos_keychain"
    } else if cfg!(target_os = "linux") {
        "linux_secret_service"
    } else {
        "unavailable"
    }
}

#[allow(dead_code)]
pub(super) fn dpapi_supported() -> bool {
    backend_availability().0
}

fn backend_availability() -> (bool, Option<String>) {
    #[cfg(target_os = "windows")]
    {
        (windows_dpapi::is_supported(), None)
    }
    #[cfg(target_os = "macos")]
    {
        macos_keychain::availability()
    }
    #[cfg(target_os = "linux")]
    {
        linux_secret::availability()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        (
            false,
            Some("OS encrypted key vault is unavailable on this platform".to_string()),
        )
    }
}

/// Resolves the on-disk location for the OS encrypted key vault / metadata index.
/// Under unit tests, always isolates inside `data_dir` so real user state is untouched.
pub(super) fn resolve_vault_path(data_dir: &Path) -> PathBuf {
    #[cfg(test)]
    {
        data_dir.join(VAULT_FILE_NAME)
    }
    #[cfg(not(test))]
    {
        if let Ok(explicit) = std::env::var("SOMA_VAULT_PATH")
            && !explicit.trim().is_empty()
        {
            return PathBuf::from(explicit.trim());
        }
        let is_default_rel = matches!(data_dir.to_str(), Some(".soma" | "./.soma" | ".\\.soma"));
        if !is_default_rel {
            return data_dir.join(VAULT_FILE_NAME);
        }
        #[cfg(target_os = "windows")]
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata.trim())
                .join("axon-soma")
                .join(VAULT_FILE_NAME);
        }
        #[cfg(not(target_os = "windows"))]
        {
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
                && !xdg.trim().is_empty()
            {
                return PathBuf::from(xdg.trim())
                    .join("axon-soma")
                    .join(VAULT_FILE_NAME);
            }
            if let Ok(home) = std::env::var("HOME")
                && !home.trim().is_empty()
            {
                return PathBuf::from(home.trim())
                    .join(".config")
                    .join("axon-soma")
                    .join(VAULT_FILE_NAME);
            }
        }
        data_dir.join(VAULT_FILE_NAME)
    }
}

pub(super) fn validate_provider_key_id(raw: &str) -> Result<String, DesktopError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DesktopError::InvalidRequest(
            "provider_id is required for key vault".to_string(),
        ));
    }
    if trimmed.len() > MAX_PROVIDER_ID_LEN {
        return Err(DesktopError::InvalidRequest(
            "provider_id exceeds maximum length".to_string(),
        ));
    }
    if trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '|'))
    {
        return Err(DesktopError::InvalidRequest(
            "provider_id contains unsupported characters".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

pub(super) fn list_saved_providers(path: &Path) -> Vec<String> {
    #[cfg(target_os = "windows")]
    return windows_dpapi::list_saved_providers(path);
    #[cfg(target_os = "macos")]
    return macos_keychain::list_saved_providers(path);
    #[cfg(target_os = "linux")]
    return linux_secret::list_saved_providers(path);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Vec::new()
    }
}

pub(super) fn vault_status(path: &Path) -> VaultStatusResponse {
    let (supported, diagnostic) = backend_availability();
    VaultStatusResponse {
        ok: true,
        supported,
        backend: vault_backend().to_string(),
        diagnostic,
        saved_providers: list_saved_providers(path),
    }
}

pub(super) fn save_secret(
    path: &Path,
    provider_id: &str,
    plaintext_secret: &str,
) -> Result<Vec<String>, DesktopError> {
    let key_id = validate_provider_key_id(provider_id)?;
    let secret = plaintext_secret.trim();
    if secret.is_empty() {
        return Err(DesktopError::InvalidRequest(
            "api_key cannot be empty when saving to vault".to_string(),
        ));
    }
    #[cfg(target_os = "windows")]
    return windows_dpapi::save_secret(path, &key_id, secret);
    #[cfg(target_os = "macos")]
    return macos_keychain::save_secret(path, &key_id, secret);
    #[cfg(target_os = "linux")]
    return linux_secret::save_secret(path, &key_id, secret);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (path, key_id, secret);
        Err(DesktopError::InvalidRequest(
            "OS encrypted key vault is unavailable on this platform".to_string(),
        ))
    }
}

pub(super) fn load_secret(path: &Path, provider_id: &str) -> Result<Option<String>, DesktopError> {
    let key_id = validate_provider_key_id(provider_id)?;
    #[cfg(target_os = "windows")]
    return windows_dpapi::load_secret(path, &key_id);
    #[cfg(target_os = "macos")]
    return macos_keychain::load_secret(path, &key_id);
    #[cfg(target_os = "linux")]
    return linux_secret::load_secret(path, &key_id);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (path, key_id);
        Ok(None)
    }
}

pub(super) fn delete_secret(path: &Path, provider_id: &str) -> Result<Vec<String>, DesktopError> {
    let key_id = validate_provider_key_id(provider_id)?;
    #[cfg(target_os = "windows")]
    return windows_dpapi::delete_secret(path, &key_id);
    #[cfg(target_os = "macos")]
    return macos_keychain::delete_secret(path, &key_id);
    #[cfg(target_os = "linux")]
    return linux_secret::delete_secret(path, &key_id);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (path, key_id);
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_rejects_invalid_provider_ids() {
        assert!(validate_provider_key_id("").is_err());
        assert!(validate_provider_key_id("../escape").is_err());
        assert!(validate_provider_key_id("bad id with spaces").is_err());
        assert!(validate_provider_key_id("openai").is_ok());
        assert!(validate_provider_key_id("openrouter:main").is_ok());
    }
}
