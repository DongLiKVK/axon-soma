#[cfg(target_os = "macos")]
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use crate::DesktopError;

#[allow(dead_code)]
pub(crate) const SERVICE_NAME: &str = "axon-soma-vault";
#[cfg(target_os = "macos")]
const SECURITY_BIN: &str = "/usr/bin/security";

/// Builds arguments for `security find-generic-password` to retrieve a secret via stdout.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn build_find_args(account: &str) -> Vec<String> {
    [
        "find-generic-password",
        "-s",
        SERVICE_NAME,
        "-a",
        account,
        "-w",
    ]
    .map(Into::into)
    .into()
}

/// Builds arguments for `security delete-generic-password`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn build_delete_args(account: &str) -> Vec<String> {
    ["delete-generic-password", "-s", SERVICE_NAME, "-a", account]
        .map(Into::into)
        .into()
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn escape_security_token(value: &str) -> Result<String, DesktopError> {
    if value.contains(['\0', '\r', '\n']) {
        return Err(DesktopError::InvalidRequest(
            "keychain value cannot contain NUL or newline characters".to_string(),
        ));
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if matches!(ch, '\\' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

/// Formats a single interactive batch line for `/usr/bin/security -i` so secrets
/// are passed over stdin rather than exposed in process argv.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn format_add_batch_line(account: &str, secret: &str) -> Result<String, DesktopError> {
    let acc = escape_security_token(account)?;
    let sec = escape_security_token(secret)?;
    Ok(format!(
        "add-generic-password -U -s \"{SERVICE_NAME}\" -a {acc} -w {sec}\n"
    ))
}

/// Parses stdout from `security find-generic-password -w`, stripping trailing line endings.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_secret_output(raw: &str) -> Option<String> {
    let s = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    (!s.is_empty()).then(|| s.to_string())
}

#[cfg(target_os = "macos")]
fn index_path(vault_path: &Path) -> PathBuf {
    vault_path.with_extension("keychain-index.json")
}

#[cfg(target_os = "macos")]
fn read_index(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(index_path(path))
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|items| items.into_iter().collect())
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn write_index(path: &Path, providers: &BTreeSet<String>) -> Result<(), DesktopError> {
    let idx = index_path(path);
    if let Some(p) = idx.parent()
        && !p.as_os_str().is_empty()
    {
        std::fs::create_dir_all(p).map_err(|e| DesktopError::Io(e.to_string()))?;
    }
    let bytes = serde_json::to_vec_pretty(&providers.iter().collect::<Vec<_>>())
        .map_err(|e| DesktopError::Io(e.to_string()))?;
    std::fs::write(idx, bytes).map_err(|e| DesktopError::Io(e.to_string()))
}

#[cfg(target_os = "macos")]
pub(super) fn availability() -> (bool, Option<String>) {
    if Path::new(SECURITY_BIN).exists() {
        (true, None)
    } else {
        (
            false,
            Some(format!("macOS Keychain helper missing at {SECURITY_BIN}")),
        )
    }
}

#[cfg(target_os = "macos")]
pub(super) fn list_saved_providers(path: &Path) -> Vec<String> {
    read_index(path).into_iter().collect()
}

#[cfg(target_os = "macos")]
pub(super) fn save_secret(
    path: &Path,
    key_id: &str,
    secret: &str,
) -> Result<Vec<String>, DesktopError> {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let line = format_add_batch_line(key_id, secret)?;
    let mut child = Command::new(SECURITY_BIN)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DesktopError::Io(format!("spawn {SECURITY_BIN}: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(line.as_bytes())
            .map_err(|e| DesktopError::Io(e.to_string()))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| DesktopError::Io(e.to_string()))?;
    if !out.status.success() {
        return Err(DesktopError::Io(format!(
            "Keychain save failed ({:?})",
            out.status.code()
        )));
    }
    let mut providers = read_index(path);
    providers.insert(key_id.to_string());
    write_index(path, &providers)?;
    Ok(providers.into_iter().collect())
}

#[cfg(target_os = "macos")]
pub(super) fn load_secret(_path: &Path, key_id: &str) -> Result<Option<String>, DesktopError> {
    let out = std::process::Command::new(SECURITY_BIN)
        .args(build_find_args(key_id))
        .output()
        .map_err(|e| DesktopError::Io(format!("run {SECURITY_BIN}: {e}")))?;
    if !out.status.success() {
        return if out.status.code() == Some(44) {
            Ok(None)
        } else {
            Err(DesktopError::Io(format!(
                "Keychain lookup failed ({:?})",
                out.status.code()
            )))
        };
    }
    let raw = String::from_utf8(out.stdout)
        .map_err(|_| DesktopError::Io("keychain secret is not valid UTF-8".into()))?;
    Ok(parse_secret_output(&raw))
}

#[cfg(target_os = "macos")]
pub(super) fn delete_secret(path: &Path, key_id: &str) -> Result<Vec<String>, DesktopError> {
    let out = std::process::Command::new(SECURITY_BIN)
        .args(build_delete_args(key_id))
        .output()
        .map_err(|e| DesktopError::Io(format!("run {SECURITY_BIN}: {e}")))?;
    if !out.status.success() && out.status.code() != Some(44) {
        return Err(DesktopError::Io(format!(
            "Keychain delete failed ({:?})",
            out.status.code()
        )));
    }
    let mut providers = read_index(path);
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
    fn find_and_delete_args_use_service_and_account() {
        let find = build_find_args("openai").join(" ");
        assert_eq!(
            find,
            "find-generic-password -s axon-soma-vault -a openai -w"
        );
        let del = build_delete_args("anthropic").join(" ");
        assert_eq!(
            del,
            "delete-generic-password -s axon-soma-vault -a anthropic"
        );
    }

    #[test]
    fn add_batch_line_escapes_and_rejects_control_chars() {
        let line = format_add_batch_line("openai", r#"mock-"key"\123"#).unwrap();
        assert!(line.starts_with("add-generic-password -U -s \"axon-soma-vault\""));
        assert!(line.contains(r#"-a "openai""#) && line.contains(r#"-w "mock-\"key\"\\123""#));
        assert!(line.ends_with('\n'));
        for bad in ["bad\nline", "bad\rline", "bad\0nul"] {
            assert!(format_add_batch_line("openai", bad).is_err());
        }
    }

    #[test]
    fn parse_secret_output_strips_single_line_ending() {
        for (raw, exp) in [
            ("mock-tok-1\n", Some("mock-tok-1")),
            ("mock-tok-2\r\n", Some("mock-tok-2")),
            ("\n", None),
            ("", None),
        ] {
            assert_eq!(parse_secret_output(raw).as_deref(), exp);
        }
    }
}
