//! Strict environment allowlist and credential-stripping sanitization.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

use crate::sandbox::{SandboxProfile, WindowsShellBackend};

const SENSITIVE_ENV_PREFIXES: &[&str] = &[
    "AXON_",
    "SOMA_INTERNAL_",
    "AWS_",
    "AZURE_",
    "GCP_",
    "GOOGLE_CLOUD_",
    "OPENAI_",
    "ANTHROPIC_",
    "GEMINI_",
    "DEEPSEEK_",
    "GITHUB_",
    "GH_",
    "GITLAB_",
    "STRIPE_",
    "SLACK_",
    "DISCORD_",
    "NPM_",
    "PYPI_",
    "DOCKER_",
    "KUBE",
    "SSH_",
    "GPG_",
    "LD_",
    "DYLD_",
    "PYTHON",
    "NODE_OPTIONS",
    "PERL5",
    "RUBYOPT",
    "CLASSPATH",
    "BASH_ENV",
    "ZDOTDIR",
    "PROMPT_COMMAND",
    "PS4",
];

const SENSITIVE_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_PASSWD",
    "_PWD",
    "_PRIVATE_KEY",
    "_ACCESS_KEY",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "_AUTH",
    "_COOKIE",
    "_SESSION",
    "_CERT",
    "_DSN",
    "_CONNECTION_STRING",
    "_KEY",
];

const SENSITIVE_ENV_EXACT: &[&str] = &[
    "DATABASE_URL",
    "REDIS_URL",
    "MONGO_URI",
    "COOKIE",
    "AUTHORIZATION",
    "BEARER",
    "HF_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "NUGET_API_KEY",
    "PGPASSWORD",
    "MYSQL_PWD",
    "HISTFILE",
    "NETRC",
    "ENV",
];

#[cfg(windows)]
const STRICT_ALLOWLIST_KEYS: &[&str] = &[
    "PATH",
    "PATHEXT",
    "COMSPEC",
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "TEMP",
    "TMP",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "NO_COLOR",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "GOPATH",
    "GOROOT",
    "MSYS_NO_PATHCONV",
    "MSYS2_ARG_CONV_EXCL",
];

#[cfg(windows)]
const STANDARD_EXTRA_ALLOWLIST_KEYS: &[&str] = &[
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "GOPATH",
    "GOROOT",
    "GOMODCACHE",
    "GOCACHE",
    "CARGO_TERM_COLOR",
];

#[cfg(not(windows))]
const STRICT_ALLOWLIST_KEYS: &[&str] = &[
    "PATH",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "NO_COLOR",
    "SHELL",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "GOPATH",
    "GOROOT",
    "MSYS_NO_PATHCONV",
    "MSYS2_ARG_CONV_EXCL",
];

#[cfg(not(windows))]
const STANDARD_EXTRA_ALLOWLIST_KEYS: &[&str] = &[
    "USER",
    "LOGNAME",
    "HOME",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "GOPATH",
    "GOROOT",
    "GOMODCACHE",
    "GOCACHE",
    "XDG_CACHE_HOME",
    "CARGO_TERM_COLOR",
];

/// Returns `true` if `key` matches any known secret, credential, or loader-hijack variable.
#[must_use]
pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_ENV_EXACT.iter().any(|exact| upper == *exact)
        || SENSITIVE_ENV_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        || SENSITIVE_ENV_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
}

/// Returns `true` if `key` is explicitly allowlisted for `profile` on the current OS.
#[must_use]
pub fn is_allowlisted_env_key(key: &str, profile: SandboxProfile) -> bool {
    let upper = key.to_ascii_uppercase();
    match profile {
        SandboxProfile::Off => true,
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict => {
            STRICT_ALLOWLIST_KEYS.contains(&upper.as_str())
        }
        SandboxProfile::WorkspaceStandard => {
            STRICT_ALLOWLIST_KEYS.contains(&upper.as_str())
                || STANDARD_EXTRA_ALLOWLIST_KEYS.contains(&upper.as_str())
        }
    }
}

/// Filters an iterator of string environment pairs according to `profile`.
///
/// - `WorkspaceStandard` / `WorkspaceStrict`: strict allowlist AND `!is_sensitive_env_key`.
/// - `WorkspaceStrict` on Unix: overrides `HOME` to `workspace_root` when provided.
/// - `Off`: strips sensitive keys while passing through all other variables.
#[must_use]
pub fn collect_sanitized_env<I, K, V>(
    source: I,
    profile: SandboxProfile,
    workspace_root: Option<&Path>,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut out = BTreeMap::new();
    let mut orig_userprofile: Option<String> = None;
    let mut orig_home: Option<String> = None;
    for (raw_k, raw_v) in source {
        let key = raw_k.as_ref();
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            continue;
        }
        let val = raw_v.as_ref();
        if !val.trim().is_empty() {
            if key.eq_ignore_ascii_case("USERPROFILE") {
                orig_userprofile = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("HOME") {
                orig_home = Some(val.to_string());
            }
        }
        if is_sensitive_env_key(key) {
            continue;
        }
        if profile != SandboxProfile::Off && !is_allowlisted_env_key(key, profile) {
            continue;
        }
        out.insert(key.to_string(), val.to_string());
    }

    let host_home = if cfg!(windows) {
        orig_userprofile.or(orig_home)
    } else {
        orig_home.or(orig_userprofile)
    };
    if let Some(home_path) = host_home {
        for (env_name, subdir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
            let already_set = out
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case(env_name) && !v.trim().is_empty());
            if !already_set {
                let candidate = Path::new(&home_path).join(subdir);
                if candidate.is_dir() {
                    out.insert(
                        env_name.to_string(),
                        candidate.to_string_lossy().into_owned(),
                    );
                }
            }
        }
    }

    #[cfg(not(windows))]
    if matches!(
        profile,
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
    ) && let Some(ws) = workspace_root
    {
        out.insert("HOME".to_string(), ws.to_string_lossy().into_owned());
    }
    #[cfg(windows)]
    let _ = workspace_root;

    out
}

/// Filters an iterator of `OsStr` environment pairs according to `profile`.
#[must_use]
pub fn collect_sanitized_env_os<I, K, V>(
    source: I,
    profile: SandboxProfile,
    workspace_root: Option<&Path>,
) -> BTreeMap<OsString, OsString>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut out = BTreeMap::new();
    let mut orig_userprofile: Option<OsString> = None;
    let mut orig_home: Option<OsString> = None;
    for (raw_k, raw_v) in source {
        let k_os = raw_k.as_ref();
        let key = k_os.to_string_lossy();
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            continue;
        }
        let v_os = raw_v.as_ref();
        if !v_os.is_empty() {
            if key.eq_ignore_ascii_case("USERPROFILE") {
                orig_userprofile = Some(v_os.to_os_string());
            } else if key.eq_ignore_ascii_case("HOME") {
                orig_home = Some(v_os.to_os_string());
            }
        }
        if is_sensitive_env_key(&key) {
            continue;
        }
        if profile != SandboxProfile::Off && !is_allowlisted_env_key(&key, profile) {
            continue;
        }
        out.insert(k_os.to_os_string(), v_os.to_os_string());
    }

    let host_home = if cfg!(windows) {
        orig_userprofile.or(orig_home)
    } else {
        orig_home.or(orig_userprofile)
    };
    if let Some(home_path) = host_home {
        for (env_name, subdir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
            let already_set = out
                .iter()
                .any(|(k, v)| k.to_string_lossy().eq_ignore_ascii_case(env_name) && !v.is_empty());
            if !already_set {
                let candidate = Path::new(&home_path).join(subdir);
                if candidate.is_dir() {
                    out.insert(OsString::from(env_name), candidate.into_os_string());
                }
            }
        }
    }

    #[cfg(not(windows))]
    if matches!(
        profile,
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
    ) && let Some(ws) = workspace_root
    {
        out.insert(OsString::from("HOME"), ws.as_os_str().to_os_string());
    }
    #[cfg(windows)]
    let _ = workspace_root;

    out
}

/// Clears `cmd`'s environment and populates it strictly from the current process environment
/// filtered through `profile`.
pub fn apply_sandboxed_env(cmd: &mut Command, profile: SandboxProfile, workspace_root: &Path) {
    apply_sandboxed_env_from_iter_for_windows_shell(
        cmd,
        std::env::vars_os(),
        profile,
        workspace_root,
        None,
    );
}

/// Clears `cmd`'s environment and populates it strictly from the current process environment
/// filtered through `profile`, applying Git Bash `usr/bin` tail-append while preserving default
/// MSYS2 POSIX-to-Windows path conversion for native tools (allowlisted caller overrides still
/// pass through).
pub fn apply_sandboxed_env_for_windows_shell(
    cmd: &mut Command,
    profile: SandboxProfile,
    workspace_root: &Path,
    windows_shell: Option<&WindowsShellBackend>,
) {
    apply_sandboxed_env_from_iter_for_windows_shell(
        cmd,
        std::env::vars_os(),
        profile,
        workspace_root,
        windows_shell,
    );
}

/// Clears `cmd`'s environment and populates it strictly from `source` filtered through `profile`.
///
/// Accepting an explicit iterator allows deterministic secret-injection testing without mutating
/// global process state (`std::env::set_var` is `unsafe` in Rust 2024).
pub fn apply_sandboxed_env_from_iter<I, K, V>(
    cmd: &mut Command,
    source: I,
    profile: SandboxProfile,
    workspace_root: &Path,
) where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    apply_sandboxed_env_from_iter_for_windows_shell(cmd, source, profile, workspace_root, None);
}

/// Clears `cmd`'s environment and populates it strictly from `source` filtered through `profile`,
/// applying Git Bash `usr/bin` tail-append when `windows_shell` selects
/// [`WindowsShellBackend::GitBash`]. Default MSYS2 path conversion is left enabled so native
/// Windows tools (`python`, `rustc`, `node`) resolve `/tmp/...` and `/c/...` arguments; callers
/// needing `MSYS_NO_PATHCONV=1` may pass it explicitly via the allowlist.
pub fn apply_sandboxed_env_from_iter_for_windows_shell<I, K, V>(
    cmd: &mut Command,
    source: I,
    profile: SandboxProfile,
    workspace_root: &Path,
    windows_shell: Option<&WindowsShellBackend>,
) where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut filtered = collect_sanitized_env_os(source, profile, Some(workspace_root));
    if let Some(WindowsShellBackend::GitBash { usr_bin, .. }) = windows_shell
        && let Some(usr_bin_dir) = usr_bin
        && usr_bin_dir.is_dir()
    {
        append_dir_to_path_tail(&mut filtered, usr_bin_dir);
    }
    cmd.env_clear();
    for (k, v) in filtered {
        cmd.env(k, v);
    }
}

fn append_dir_to_path_tail(env_map: &mut BTreeMap<OsString, OsString>, dir_to_append: &Path) {
    let target_norm = dir_to_append
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    let existing_key = env_map
        .keys()
        .find(|k| k.to_string_lossy().eq_ignore_ascii_case("PATH"))
        .cloned();
    if let Some(key) = existing_key {
        let current_val = env_map.get(&key).cloned().unwrap_or_default();
        let mut paths: Vec<_> = std::env::split_paths(&current_val).collect();
        let already_present = paths.iter().any(|p| {
            let norm = p
                .to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
                .to_ascii_lowercase();
            norm == target_norm
        });
        if !already_present {
            paths.push(dir_to_append.to_path_buf());
            if let Ok(joined) = std::env::join_paths(paths) {
                env_map.insert(key, joined);
            }
        }
    } else if let Ok(joined) = std::env::join_paths([dir_to_append]) {
        env_map.insert(OsString::from("PATH"), joined);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_keys_are_detected_case_insensitively() {
        for key in [
            "OPENAI_API_KEY",
            "openai_api_key",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "CUSTOM_SECRET",
            "DATABASE_URL",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "NODE_OPTIONS",
            "AXON_INTERNAL_KEY",
        ] {
            assert!(is_sensitive_env_key(key), "expected sensitive: {key}");
        }
        for key in ["PATH", "LANG", "TERM", "LC_ALL"] {
            assert!(!is_sensitive_env_key(key), "expected safe: {key}");
        }
    }

    #[test]
    fn allowlist_drops_unlisted_and_sensitive_vars() {
        let ws = Path::new("/tmp/ws");
        let vars = vec![
            ("PATH", "/usr/bin"),
            ("LANG", "C.UTF-8"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("MY_PRIVATE_VAR", "leak"),
        ];
        let strict = collect_sanitized_env(vars, SandboxProfile::WorkspaceStrict, Some(ws));
        assert!(strict.contains_key("PATH"));
        assert!(strict.contains_key("LANG"));
        assert!(!strict.contains_key("OPENAI_API_KEY"));
        assert!(!strict.contains_key("MY_PRIVATE_VAR"));
    }
}
