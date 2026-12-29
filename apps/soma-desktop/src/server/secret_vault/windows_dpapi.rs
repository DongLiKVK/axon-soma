#[cfg(target_os = "windows")]
use {
    super::windows_dpapi_cs as cs,
    crate::DesktopError,
    serde::{Deserialize, Serialize},
    std::collections::BTreeMap,
    std::io::Write,
    std::os::windows::process::CommandExt,
    std::path::Path,
    std::process::{Command, Stdio},
    std::sync::Mutex,
    std::sync::atomic::{AtomicU64, Ordering},
    std::time::{SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "windows")]
const VAULT_VERSION: u32 = 1;
#[cfg(target_os = "windows")]
pub(super) const DPAPI_SCHEME: &str = "windows_dpapi_current_user_v1";
#[cfg(target_os = "windows")]
pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(target_os = "windows")]
static VAULT_LOCK: Mutex<()> = Mutex::new(());
#[cfg(target_os = "windows")]
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "windows")]
pub(super) const WIN_DPAPI_PROTECT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'; if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
Add-Type -AssemblyName System.Security; $raw = [Console]::In.ReadToEnd().Trim(); if (-not $raw) { exit 2 }
$b = [Convert]::FromBase64String($raw); $e = [Text.Encoding]::UTF8.GetBytes('axon-soma-dpapi-v1')
$c = [Security.Cryptography.ProtectedData]::Protect($b, $e, 'CurrentUser')
[Console]::Out.Write([Convert]::ToBase64String($c))"#;

#[cfg(target_os = "windows")]
pub(super) const WIN_DPAPI_UNPROTECT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'; if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
Add-Type -AssemblyName System.Security; $raw = [Console]::In.ReadToEnd().Trim(); if (-not $raw) { exit 2 }
$c = [Convert]::FromBase64String($raw); $e = [Text.Encoding]::UTF8.GetBytes('axon-soma-dpapi-v1')
$b = [Security.Cryptography.ProtectedData]::Unprotect($c, $e, 'CurrentUser')
[Console]::Out.Write([Convert]::ToBase64String($b))"#;

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct VaultFile {
    #[serde(default = "default_vault_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, VaultEntry>,
}

#[cfg(target_os = "windows")]
fn default_vault_version() -> u32 {
    VAULT_VERSION
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultEntry {
    scheme: String,
    ciphertext_b64: String,
    updated_at_ms: u64,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(super) fn is_supported() -> bool {
    cfg!(target_os = "windows")
}

#[cfg(target_os = "windows")]
fn io_err(msg: &str, err: impl std::fmt::Display) -> DesktopError {
    DesktopError::Io(format!("{msg}: {err}"))
}

#[cfg(target_os = "windows")]
fn read_vault_file(path: &Path) -> Result<VaultFile, DesktopError> {
    if !path.exists() {
        return Ok(VaultFile {
            version: VAULT_VERSION,
            entries: BTreeMap::new(),
        });
    }
    let raw = std::fs::read_to_string(path).map_err(|e| io_err("failed to read key vault", e))?;
    serde_json::from_str::<VaultFile>(&raw).map_err(|e| io_err("failed to parse key vault", e))
}

#[cfg(target_os = "windows")]
fn write_vault_file(path: &Path, file: &VaultFile) -> Result<(), DesktopError> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(p).map_err(|e| io_err("failed to create vault dir", e))?;
    }
    let data = serde_json::to_vec_pretty(file).map_err(|e| io_err("failed to encode vault", e))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("dpapi.{}.{seq}.tmp", std::process::id()));
    let res = std::fs::write(&tmp, &data)
        .map_err(|e| io_err("failed to write vault temp file", e))
        .and_then(|()| {
            std::fs::rename(&tmp, path).map_err(|e| io_err("failed to persist key vault", e))
        });
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(target_os = "windows")]
pub(super) fn list_saved_providers(path: &Path) -> Vec<String> {
    read_vault_file(path)
        .map(|vf| vf.entries.into_keys().collect())
        .unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn vault_dir_for(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(target_os = "windows")]
pub(super) fn save_secret(
    path: &Path,
    key_id: &str,
    secret: &str,
) -> Result<Vec<String>, DesktopError> {
    let b64 = axon_protocol::base64_encode(secret.as_bytes());
    let ciphertext_b64 = dpapi_op(vault_dir_for(path), true, &b64)?;
    let updated_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut vault = read_vault_file(path)?;
    vault.version = VAULT_VERSION;
    vault.entries.insert(
        key_id.to_string(),
        VaultEntry {
            scheme: DPAPI_SCHEME.to_string(),
            ciphertext_b64,
            updated_at_ms,
        },
    );
    write_vault_file(path, &vault)?;
    Ok(vault.entries.into_keys().collect())
}

#[cfg(target_os = "windows")]
pub(super) fn load_secret(path: &Path, key_id: &str) -> Result<Option<String>, DesktopError> {
    let vault = read_vault_file(path)?;
    let Some(entry) = vault.entries.get(key_id) else {
        return Ok(None);
    };
    if entry.scheme != DPAPI_SCHEME {
        return Err(DesktopError::Io(
            "unsupported key vault encryption scheme".into(),
        ));
    }
    let plain_b64 = dpapi_op(vault_dir_for(path), false, entry.ciphertext_b64.trim())?;
    let plain = axon_protocol::base64_decode(&plain_b64)
        .map_err(|_| DesktopError::Io("failed to decode decrypted DPAPI payload".into()))?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| DesktopError::Io("decrypted key vault entry is not valid UTF-8".into()))
}

#[cfg(target_os = "windows")]
pub(super) fn delete_secret(path: &Path, key_id: &str) -> Result<Vec<String>, DesktopError> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut vault = read_vault_file(path)?;
    vault.entries.remove(key_id);
    if path.exists() || !vault.entries.is_empty() {
        write_vault_file(path, &vault)?;
    }
    Ok(vault.entries.into_keys().collect())
}

#[cfg(target_os = "windows")]
pub(super) fn run_dpapi_script(script: &str, input_b64: &str) -> Result<String, DesktopError> {
    let run = |exe: &str| {
        let mut child = Command::new(exe)
            .creation_flags(CREATE_NO_WINDOW)
            .env("NO_COLOR", "1")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input_b64.as_bytes())?;
        }
        cs::wait_output_with_timeout(child, cs::DPAPI_RUN_TIMEOUT)
    };
    let out = run("pwsh.exe")
        .or_else(|_| run("powershell.exe"))
        .map_err(|e| io_err("failed to invoke PowerShell for DPAPI", e))?;
    if !out.status.success() {
        return Err(DesktopError::Io(format!(
            "Windows DPAPI operation failed (exit {:?})",
            out.status.code()
        )));
    }
    let out_b64 = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out_b64.is_empty() {
        return Err(DesktopError::Io(
            "Windows DPAPI returned empty output".into(),
        ));
    }
    Ok(out_b64)
}

#[cfg(target_os = "windows")]
fn dpapi_op(vault_dir: &Path, protect: bool, b64: &str) -> Result<String, DesktopError> {
    let (op, script) = if protect {
        ("protect", WIN_DPAPI_PROTECT_SCRIPT)
    } else {
        ("unprotect", WIN_DPAPI_UNPROTECT_SCRIPT)
    };
    if let Some(helper) = cs::ensure_dpapi_helper_exe(vault_dir)
        && let Ok(out) = cs::run_dpapi_helper(&helper, op, b64)
    {
        return Ok(out);
    }
    run_dpapi_script(script, b64)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::super::VAULT_FILE_NAME;
    use super::*;

    #[test]
    fn dpapi_vault_roundtrip_hides_plaintext_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault_path = dir.path().join(VAULT_FILE_NAME);
        let secret = "mock-dpapi-roundtrip-secret-9f8e7d6c5b4a";
        assert_eq!(
            save_secret(&vault_path, "openai", secret).unwrap(),
            vec!["openai"]
        );
        let raw = std::fs::read_to_string(&vault_path).expect("read vault file");
        assert!(!raw.contains(secret) && raw.contains(DPAPI_SCHEME));
        assert_eq!(
            load_secret(&vault_path, "openai").unwrap().as_deref(),
            Some(secret)
        );
        assert!(delete_secret(&vault_path, "openai").unwrap().is_empty());
        assert_eq!(load_secret(&vault_path, "openai").unwrap(), None);
    }
}
