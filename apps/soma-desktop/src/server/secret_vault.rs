use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::header::{ACCEPT, HOST};
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1 as client_http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::DesktopError;

const VAULT_FILE_NAME: &str = "key-vault.dpapi.json";
const VAULT_VERSION: u32 = 1;
const DPAPI_SCHEME: &str = "windows_dpapi_current_user_v1";
const MAX_PROVIDER_ID_LEN: usize = 128;
const LOCAL_DISCOVERY_TIMEOUT_MS: u64 = 800;
const MAX_LOCAL_DISCOVERY_BODY_BYTES: usize = 256 * 1024;
const MAX_DISCOVERED_MODELS: usize = 120;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "windows")]
const WIN_DPAPI_PROTECT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Security
$raw = [Console]::In.ReadToEnd().Trim()
if (-not $raw) { exit 2 }
$b = [Convert]::FromBase64String($raw)
$e = [System.Text.Encoding]::UTF8.GetBytes('axon-soma-dpapi-v1')
$c = [System.Security.Cryptography.ProtectedData]::Protect($b, $e, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
[Console]::Out.Write([Convert]::ToBase64String($c))
"#;

#[cfg(target_os = "windows")]
const WIN_DPAPI_UNPROTECT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Security
$raw = [Console]::In.ReadToEnd().Trim()
if (-not $raw) { exit 2 }
$c = [Convert]::FromBase64String($raw)
$e = [System.Text.Encoding]::UTF8.GetBytes('axon-soma-dpapi-v1')
$b = [System.Security.Cryptography.ProtectedData]::Unprotect($c, $e, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
[Console]::Out.Write([Convert]::ToBase64String($b))
"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct VaultFile {
    #[serde(default = "default_vault_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, VaultEntry>,
}

fn default_vault_version() -> u32 {
    VAULT_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultEntry {
    scheme: String,
    ciphertext_b64: String,
    updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct VaultStatusResponse {
    pub ok: bool,
    pub supported: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct DiscoveredLocalService {
    pub provider_id: String,
    pub label: String,
    pub endpoint_url: String,
    pub api_format: String,
    pub models: Vec<String>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct LocalDiscoveryResponse {
    pub ok: bool,
    pub discovered: Vec<DiscoveredLocalService>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(super) fn dpapi_supported() -> bool {
    cfg!(target_os = "windows")
}

/// Resolves the on-disk location for the DPAPI encrypted key vault.
/// Under unit tests, always isolates inside `data_dir` so real user state is untouched.
pub(super) fn resolve_vault_path(data_dir: &Path) -> PathBuf {
    #[cfg(test)]
    {
        data_dir.join(VAULT_FILE_NAME)
    }

    #[cfg(not(test))]
    {
        if let Ok(explicit) = std::env::var("SOMA_VAULT_PATH") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        let is_default_relative =
            matches!(data_dir.to_str(), Some(".soma" | "./.soma" | ".\\.soma"));
        if !is_default_relative {
            return data_dir.join(VAULT_FILE_NAME);
        }
        #[cfg(target_os = "windows")]
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join("axon-soma")
                    .join(VAULT_FILE_NAME);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
                let trimmed = xdg.trim();
                if !trimmed.is_empty() {
                    return PathBuf::from(trimmed)
                        .join("axon-soma")
                        .join(VAULT_FILE_NAME);
                }
            }
            if let Ok(home) = std::env::var("HOME") {
                let trimmed = home.trim();
                if !trimmed.is_empty() {
                    return PathBuf::from(trimmed)
                        .join(".config")
                        .join("axon-soma")
                        .join(VAULT_FILE_NAME);
                }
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

fn read_vault_file(path: &Path) -> Result<VaultFile, DesktopError> {
    if !path.exists() {
        return Ok(VaultFile {
            version: VAULT_VERSION,
            entries: BTreeMap::new(),
        });
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|err| DesktopError::Io(format!("failed to read key vault: {err}")))?;
    serde_json::from_str::<VaultFile>(&raw)
        .map_err(|err| DesktopError::Io(format!("failed to parse key vault: {err}")))
}

fn write_vault_file(path: &Path, file: &VaultFile) -> Result<(), DesktopError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|err| DesktopError::Io(format!("failed to create key vault dir: {err}")))?;
    }
    let serialized = serde_json::to_vec_pretty(file)
        .map_err(|err| DesktopError::Io(format!("failed to serialize key vault: {err}")))?;
    let tmp_path = path.with_extension("dpapi.json.tmp");
    std::fs::write(&tmp_path, &serialized)
        .map_err(|err| DesktopError::Io(format!("failed to write key vault temp file: {err}")))?;
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        // Windows rename fails if destination exists on older filesystems; fall back cleanly.
        let _ = std::fs::remove_file(&tmp_path);
        std::fs::write(path, &serialized).map_err(|write_err| {
            DesktopError::Io(format!("failed to persist key vault: {err}; {write_err}"))
        })?;
    }
    Ok(())
}

pub(super) fn list_saved_providers(path: &Path) -> Vec<String> {
    read_vault_file(path)
        .map(|vf| vf.entries.into_keys().collect())
        .unwrap_or_default()
}

pub(super) fn vault_status(path: &Path) -> VaultStatusResponse {
    VaultStatusResponse {
        ok: true,
        supported: dpapi_supported(),
        saved_providers: list_saved_providers(path),
    }
}

pub(super) fn save_secret(
    path: &Path,
    provider_id: &str,
    plaintext_secret: &str,
) -> Result<Vec<String>, DesktopError> {
    let key_id = validate_provider_key_id(provider_id)?;
    if plaintext_secret.trim().is_empty() {
        return Err(DesktopError::InvalidRequest(
            "api_key cannot be empty when saving to vault".to_string(),
        ));
    }
    let ciphertext_b64 = dpapi_protect(plaintext_secret.trim().as_bytes())?;
    let mut vault = read_vault_file(path)?;
    vault.version = VAULT_VERSION;
    vault.entries.insert(
        key_id,
        VaultEntry {
            scheme: DPAPI_SCHEME.to_string(),
            ciphertext_b64,
            updated_at_ms: now_ms(),
        },
    );
    write_vault_file(path, &vault)?;
    Ok(vault.entries.into_keys().collect())
}

pub(super) fn load_secret(path: &Path, provider_id: &str) -> Result<Option<String>, DesktopError> {
    let key_id = validate_provider_key_id(provider_id)?;
    let vault = read_vault_file(path)?;
    let Some(entry) = vault.entries.get(&key_id) else {
        return Ok(None);
    };
    if entry.scheme != DPAPI_SCHEME {
        return Err(DesktopError::Io(
            "unsupported key vault encryption scheme".to_string(),
        ));
    }
    let plain_bytes = dpapi_unprotect(&entry.ciphertext_b64)?;
    let secret = String::from_utf8(plain_bytes).map_err(|_| {
        DesktopError::Io("decrypted key vault entry is not valid UTF-8".to_string())
    })?;
    Ok(Some(secret))
}

pub(super) fn delete_secret(path: &Path, provider_id: &str) -> Result<Vec<String>, DesktopError> {
    let key_id = validate_provider_key_id(provider_id)?;
    let mut vault = read_vault_file(path)?;
    vault.entries.remove(&key_id);
    if path.exists() || !vault.entries.is_empty() {
        write_vault_file(path, &vault)?;
    }
    Ok(vault.entries.into_keys().collect())
}

#[cfg(target_os = "windows")]
fn run_dpapi_script(script: &str, input_b64: &str) -> Result<String, DesktopError> {
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let run_with = |exe: &str| {
        let mut cmd = Command::new(exe);
        cmd.creation_flags(CREATE_NO_WINDOW)
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input_b64.as_bytes())?;
        }
        child.wait_with_output()
    };

    let output = match run_with("pwsh.exe") {
        Ok(out) => out,
        Err(_) => run_with("powershell.exe").map_err(|err| {
            DesktopError::Io(format!("failed to invoke PowerShell for DPAPI: {err}"))
        })?,
    };

    if !output.status.success() {
        return Err(DesktopError::Io(format!(
            "Windows DPAPI operation failed (exit {:?})",
            output.status.code()
        )));
    }
    let out_b64 = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if out_b64.is_empty() {
        return Err(DesktopError::Io(
            "Windows DPAPI returned empty output".to_string(),
        ));
    }
    Ok(out_b64)
}

#[cfg(target_os = "windows")]
fn dpapi_protect(plain: &[u8]) -> Result<String, DesktopError> {
    let input_b64 = axon_protocol::base64_encode(plain);
    run_dpapi_script(WIN_DPAPI_PROTECT_SCRIPT, &input_b64)
}

#[cfg(target_os = "windows")]
fn dpapi_unprotect(ciphertext_b64: &str) -> Result<Vec<u8>, DesktopError> {
    let plain_b64 = run_dpapi_script(WIN_DPAPI_UNPROTECT_SCRIPT, ciphertext_b64.trim())?;
    axon_protocol::base64_decode(&plain_b64)
        .map_err(|_| DesktopError::Io("failed to decode decrypted DPAPI payload".to_string()))
}

#[cfg(not(target_os = "windows"))]
fn dpapi_protect(_plain: &[u8]) -> Result<String, DesktopError> {
    Err(DesktopError::InvalidRequest(
        "OS encrypted key vault is currently supported on Windows (DPAPI); please use environment variable mode".to_string(),
    ))
}

#[cfg(not(target_os = "windows"))]
fn dpapi_unprotect(_ciphertext_b64: &str) -> Result<Vec<u8>, DesktopError> {
    Err(DesktopError::InvalidRequest(
        "OS encrypted key vault is currently supported on Windows (DPAPI); please use environment variable mode".to_string(),
    ))
}

pub(super) async fn discover_local_models() -> LocalDiscoveryResponse {
    let (ollama, lmstudio, local_8000, local_8080) = tokio::join!(
        probe_local_service(
            11434,
            "/api/tags",
            "ollama",
            "本地 Ollama",
            "http://127.0.0.1:11434/v1",
            true,
        ),
        probe_local_service(
            1234,
            "/v1/models",
            "lmstudio",
            "本地 LM Studio",
            "http://127.0.0.1:1234/v1",
            false,
        ),
        probe_local_service(
            8000,
            "/v1/models",
            "local-8000",
            "本地推理 (:8000)",
            "http://127.0.0.1:8000/v1",
            false,
        ),
        probe_local_service(
            8080,
            "/v1/models",
            "local-8080",
            "本地推理 (:8080)",
            "http://127.0.0.1:8080/v1",
            false,
        ),
    );
    let mut discovered = Vec::new();
    for item in [ollama, lmstudio, local_8000, local_8080]
        .into_iter()
        .flatten()
    {
        discovered.push(item);
    }
    LocalDiscoveryResponse {
        ok: true,
        discovered,
    }
}

async fn probe_local_service(
    port: u16,
    path: &str,
    provider_id: &str,
    label: &str,
    endpoint_url: &str,
    is_ollama_tags: bool,
) -> Option<DiscoveredLocalService> {
    let started = Instant::now();
    let probe = timeout(Duration::from_millis(LOCAL_DISCOVERY_TIMEOUT_MS), async {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = client_http1::handshake(io).await.ok()?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(HOST, format!("127.0.0.1:{port}"))
            .header(ACCEPT, "application/json")
            .body(Full::new(Bytes::new()))
            .ok()?;
        let resp = sender.send_request(req).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body = resp.into_body().collect().await.ok()?.to_bytes();
        if body.len() > MAX_LOCAL_DISCOVERY_BODY_BYTES {
            return None;
        }
        serde_json::from_slice::<serde_json::Value>(&body).ok()
    })
    .await
    .ok()??;

    let models = extract_local_model_names(&probe, is_ollama_tags);
    let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    if models.is_empty() && !is_ollama_tags {
        // Require a recognizable OpenAI-compat models array on generic ports (:8000 / :8080).
        probe.get("data").and_then(serde_json::Value::as_array)?;
    }
    Some(DiscoveredLocalService {
        provider_id: provider_id.to_string(),
        label: label.to_string(),
        endpoint_url: endpoint_url.to_string(),
        api_format: "openai_compat".to_string(),
        models,
        latency_ms,
    })
}

fn extract_local_model_names(val: &serde_json::Value, is_ollama_tags: bool) -> Vec<String> {
    let arr = if is_ollama_tags {
        val.get("models")
    } else {
        val.get("data").or_else(|| val.get("models"))
    };
    let Some(items) = arr.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        let name = if is_ollama_tags {
            item.get("name").or_else(|| item.get("model"))
        } else {
            item.get("id").or_else(|| item.get("name"))
        }
        .and_then(serde_json::Value::as_str);
        if let Some(raw) = name {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
                if out.len() >= MAX_DISCOVERED_MODELS {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn dpapi_vault_roundtrip_hides_plaintext_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault_path = dir.path().join(VAULT_FILE_NAME);
        let secret = "mock-dpapi-roundtrip-secret-9f8e7d6c5b4a";

        let saved = save_secret(&vault_path, "openai", secret).expect("save secret");
        assert_eq!(saved, vec!["openai".to_string()]);

        let raw_on_disk = std::fs::read_to_string(&vault_path).expect("read vault file");
        assert!(
            !raw_on_disk.contains(secret),
            "vault file must never contain plaintext secret"
        );
        assert!(raw_on_disk.contains(DPAPI_SCHEME));

        let loaded = load_secret(&vault_path, "openai").expect("load secret");
        assert_eq!(loaded.as_deref(), Some(secret));

        let remaining = delete_secret(&vault_path, "openai").expect("delete secret");
        assert!(remaining.is_empty());
        assert_eq!(
            load_secret(&vault_path, "openai").expect("load after delete"),
            None
        );
    }

    #[test]
    fn vault_rejects_invalid_provider_ids() {
        assert!(validate_provider_key_id("").is_err());
        assert!(validate_provider_key_id("../escape").is_err());
        assert!(validate_provider_key_id("bad id with spaces").is_err());
        assert!(validate_provider_key_id("openai").is_ok());
        assert!(validate_provider_key_id("openrouter:main").is_ok());
    }
}
