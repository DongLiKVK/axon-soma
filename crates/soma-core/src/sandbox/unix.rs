//! Pure Unix sandbox policy and argument builders (macOS Seatbelt & Linux Bubblewrap).
//!
//! These builders are compiled unconditionally on all platforms so they can be verified directly
//! by cross-platform unit and red-team tests.

use std::path::Path;

use crate::sandbox::SandboxProfile;
use crate::sandbox::guard::{SandboxViolation, SandboxViolationKind};

const SENSITIVE_HOME_REGEX_SUFFIXES: &[&str] = &[
    r"\.ssh(/|$)",
    r"\.aws(/|$)",
    r"\.gnupg(/|$)",
    r"\.kube(/|$)",
    r"\.docker(/|$)",
    r"\.config/gh(/|$)",
    r"\.npmrc$",
    r"\.netrc$",
    r"\.pypirc$",
    r"\.cargo/credentials(\.toml)?$",
    r"Library/Keychains(/|$)",
];

const LINUX_MINIMAL_ENV_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Escapes a path string for inclusion inside an SBPL double-quoted string literal.
fn escape_sbpl_string(raw: &str) -> Result<String, SandboxViolation> {
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(SandboxViolation {
            kind: SandboxViolationKind::NullByte,
            detail: "workspace path contains NUL or control character forbidden in SBPL policy"
                .to_string(),
        });
    }
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Generates a dynamic macOS Seatbelt (`.sb` / SBPL) policy for `workspace_root` and `profile`.
///
/// - Defaults to `(deny default)`.
/// - Grants read-only access to required macOS system directories.
/// - Grants read-write access strictly to `workspace_root` (and `/private/tmp` in
///   `WorkspaceStandard` only).
/// - Explicitly denies sensitive user directories (`.ssh`, `.aws`, `.gnupg`, `.kube`, `.docker`,
///   `.config/gh`, `.npmrc`, `.netrc`, `.pypirc`, `Library/Keychains`).
/// - Under `WorkspaceStrict`, emits `(deny network*)`.
pub fn generate_macos_seatbelt_policy(
    workspace_root: &Path,
    profile: SandboxProfile,
) -> Result<String, SandboxViolation> {
    let ws_raw = workspace_root.to_string_lossy();
    let ws_escaped = escape_sbpl_string(&ws_raw)?;

    let mut lines = Vec::new();
    lines.push("(version 1)".to_string());
    lines.push("(deny default)".to_string());
    lines.push("(allow process-exec process-fork)".to_string());
    lines.push("(allow signal (target self))".to_string());
    lines.push("(allow sysctl-read)".to_string());
    lines.push("(allow mach-lookup)".to_string());

    // Read-only system runtime paths and metadata traversal for symlinked roots.
    lines.push("(allow file-read-metadata)".to_string());
    lines.push(
        "(allow file-read* (literal \"/\") (subpath \"/System\") (subpath \"/usr\") \
         (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/Library\") \
         (subpath \"/private/var/db\") (subpath \"/private/var/select\") \
         (subpath \"/var/select\") (subpath \"/opt/homebrew\") \
         (subpath \"/private/etc\") (subpath \"/etc\") (subpath \"/dev\"))"
            .to_string(),
    );
    lines.push("(allow file-read* (regex #\"^/Users/[^/]+/\\.(cargo|rustup)(/|$)\"))".to_string());
    lines.push(
        "(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") \
         (literal \"/dev/tty\"))"
            .to_string(),
    );

    // Workspace read-write access (include /private/... alias for /var or /tmp workspaces).
    lines.push(format!(
        "(allow file-read* file-write* (subpath \"{ws_escaped}\"))"
    ));
    if (ws_raw.starts_with("/var/") || ws_raw.starts_with("/tmp/"))
        && !ws_raw.starts_with("/private/")
    {
        let priv_escaped = escape_sbpl_string(&format!("/private{ws_raw}"))?;
        lines.push(format!(
            "(allow file-read* file-write* (subpath \"{priv_escaped}\"))"
        ));
    }

    match profile {
        SandboxProfile::WorkspaceStandard => {
            lines.push("(allow file-read* file-write* (subpath \"/private/tmp\"))".to_string());
            lines.push("(allow network-outbound)".to_string());
            lines.push("(allow network-inbound (local ip \"localhost:*\"))".to_string());
        }
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict => {
            lines.push("(deny network*)".to_string());
        }
        SandboxProfile::Off => {
            lines.push("(allow file-read* file-write*)".to_string());
            lines.push("(allow network*)".to_string());
        }
    }

    // Explicitly deny sensitive credential stores under any user home directory.
    if profile != SandboxProfile::Off {
        for suffix in SENSITIVE_HOME_REGEX_SUFFIXES {
            lines.push(format!(
                "(deny file-read* file-write* (regex #\"^/Users/[^/]+/{suffix}\"))"
            ));
        }
    }

    Ok(lines.join("\n"))
}

/// Builds the complete argument list passed to `sandbox-exec`.
pub fn build_macos_seatbelt_args(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> Result<Vec<String>, SandboxViolation> {
    let policy = generate_macos_seatbelt_policy(workspace_root, profile)?;
    Ok(vec![
        "-p".to_string(),
        policy,
        "/bin/sh".to_string(),
        "-c".to_string(),
        command.to_string(),
    ])
}

/// Builds the complete argument list passed to Linux `bwrap` (Bubblewrap).
///
/// Uses minimal read-only system mounts (never `--ro-bind / /`), isolates PID/IPC/UTS namespaces,
/// sets `--die-with-parent` and `--new-session`, mounts `--tmpfs /tmp` *before* binding
/// `workspace_root`, and adds `--unshare-net` + `--clearenv` under `WorkspaceStrict`.
#[must_use]
pub fn build_linux_bwrap_args(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> Vec<String> {
    let ws = workspace_root.to_string_lossy().into_owned();
    let mut args = vec![
        "--ro-bind".to_string(),
        "/usr".to_string(),
        "/usr".to_string(),
        "--ro-bind-try".to_string(),
        "/bin".to_string(),
        "/bin".to_string(),
        "--ro-bind-try".to_string(),
        "/sbin".to_string(),
        "/sbin".to_string(),
        "--ro-bind-try".to_string(),
        "/lib".to_string(),
        "/lib".to_string(),
        "--ro-bind-try".to_string(),
        "/lib64".to_string(),
        "/lib64".to_string(),
        "--ro-bind-try".to_string(),
        "/etc".to_string(),
        "/etc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
        "--bind".to_string(),
        ws.clone(),
        ws.clone(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--chdir".to_string(),
        ws.clone(),
        "--unshare-pid".to_string(),
        "--unshare-ipc".to_string(),
        "--unshare-uts".to_string(),
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
    ];

    if matches!(
        profile,
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
    ) {
        args.extend([
            "--unshare-net".to_string(),
            "--clearenv".to_string(),
            "--setenv".to_string(),
            "PATH".to_string(),
            LINUX_MINIMAL_ENV_PATH.to_string(),
            "--setenv".to_string(),
            "HOME".to_string(),
            ws,
            "--setenv".to_string(),
            "TMPDIR".to_string(),
            "/tmp".to_string(),
        ]);
    }

    args.extend([
        "--".to_string(),
        "/bin/sh".to_string(),
        "-c".to_string(),
        command.to_string(),
    ]);
    args
}

/// Wraps a Unix shell command with soft `ulimit` process and virtual-memory caps as a
/// defense-in-depth fallback inside Linux namespaces (ignoring unsupported limits cleanly).
#[must_use]
pub fn wrap_unix_rlimit_command(command: &str, max_procs: u32, max_mem_kib: usize) -> String {
    format!(
        "ulimit -u {max_procs} 2>/dev/null || true; ulimit -v {max_mem_kib} 2>/dev/null || true; {command}"
    )
}
