//! Workspace path, symlink/junction, and command preflight policy guards.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::SomaError;
use crate::sandbox::SandboxProfile;

const DOS_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

const WINDOWS_DANGEROUS_PATHS: &[&str] = &[
    "/windows/system32",
    "/windows/syswow64",
    "/windows/win.ini",
    "/windows/ntds",
    "/windows/repair",
    "c:/windows/",
    "%systemroot%/system32",
    "%windir%/system32",
    "/programdata/ssh",
    "hklm/",
    "hkcu/",
];

const UNIX_DANGEROUS_PATHS: &[&str] = &[
    "/etc/shadow",
    "/etc/passwd",
    "/etc/sudoers",
    "/root/",
    "/proc/1/",
    "/sys/kernel/",
];

const CREDENTIAL_STORE_MARKERS: &[&str] = &[
    ".ssh/",
    "id_rsa",
    "id_ed25519",
    ".aws/credentials",
    ".aws/config",
    ".gnupg/",
    ".kube/config",
    ".docker/config.json",
    ".git-credentials",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "library/keychains",
];

const SAFE_ABSOLUTE_PATHS: &[&str] = &["/dev/null", "/dev/zero", "/bin/sh", "/usr/bin/env"];

const UNIX_TOP_LEVEL_DIRS: &[&str] = &[
    "/etc", "/root", "/home", "/var", "/tmp", "/proc", "/sys", "/opt", "/usr", "/bin", "/sbin",
    "/dev", "/mnt", "/media", "/boot", "/lib", "/lib64", "/run", "/srv", "/users",
];

const STRICT_BLOCKED_NETWORK_CMDS: &[&str] = &[
    "curl",
    "wget",
    "invoke-webrequest",
    "iwr",
    "invoke-restmethod",
    "irm",
    "ssh",
    "scp",
    "sftp",
    "ftp",
    "nc",
    "ncat",
];

const POWERSHELL_BINARIES: &[&str] = &["powershell", "powershell.exe", "pwsh", "pwsh.exe"];

const POWERSHELL_ENCODED_FLAGS: &[&str] = &[
    "-e",
    "-ec",
    "-enc",
    "-encodedcommand",
    "-encodedarguments",
    "/e",
    "/ec",
    "/enc",
    "/encodedcommand",
    "/encodedarguments",
];

const SHELL_WRAPPERS: &[&str] = &[
    "cmd", "cmd.exe", "sh", "bash", "zsh", "env", "sudo", "start",
];

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// Classification of a sandbox policy or boundary violation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxViolationKind {
    NullByte,
    AbsolutePathOutsideWorkspace,
    PathTraversal,
    SymlinkOrJunctionEscape,
    AlternateDataStream,
    ReservedDeviceName,
    UncOrDevicePath,
    DangerousSystemPath,
    CredentialStoreAccess,
    PowerShellEncodedCommand,
    RestrictedNetworkCommand,
    EmptyCommand,
    MultilineCommandUnsupported,
    InvalidWorkspace,
}

/// Structured violation returned by path and command sandbox guards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxViolation {
    pub kind: SandboxViolationKind,
    pub detail: String,
}

impl SandboxViolation {
    fn new(kind: SandboxViolationKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for SandboxViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sandbox violation ({:?}): {}", self.kind, self.detail)
    }
}

impl std::error::Error for SandboxViolation {}

impl From<SandboxViolation> for SomaError {
    fn from(value: SandboxViolation) -> Self {
        Self::InvalidRequest(value.to_string())
    }
}

/// Validates a relative path string strictly inside `workspace_root`, rejecting absolute paths,
/// drive prefixes, traversal, ADS, DOS device names, UNC/device paths, and symlink/junction
/// escapes.
pub fn validate_workspace_rel_path(
    workspace_root: &Path,
    rel: &str,
    allow_missing: bool,
) -> Result<PathBuf, SandboxViolation> {
    if rel.contains('\0') {
        return Err(SandboxViolation::new(
            SandboxViolationKind::NullByte,
            "path contains NUL byte",
        ));
    }
    let trimmed = rel.trim();
    if is_unc_or_device_path(trimmed) {
        return Err(SandboxViolation::new(
            SandboxViolationKind::UncOrDevicePath,
            format!("UNC or device path forbidden: {rel}"),
        ));
    }
    if Path::new(trimmed).is_absolute()
        || has_windows_drive_prefix(trimmed)
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(SandboxViolation::new(
            SandboxViolationKind::AbsolutePathOutsideWorkspace,
            format!("absolute path forbidden for relative workspace operation: {rel}"),
        ));
    }
    validate_workspace_path(workspace_root, Path::new(trimmed), allow_missing)
}

/// Validates that `candidate` resolves strictly inside `workspace_root` without escaping via
/// traversal, alternate data streams, DOS reserved names, UNC/device paths, symlinks, or NTFS
/// junctions.
pub fn validate_workspace_path(
    workspace_root: &Path,
    candidate: &Path,
    allow_missing: bool,
) -> Result<PathBuf, SandboxViolation> {
    let raw = candidate.to_string_lossy();
    if raw.contains('\0') {
        return Err(SandboxViolation::new(
            SandboxViolationKind::NullByte,
            "path contains NUL byte",
        ));
    }
    if is_unc_or_device_path(&raw) {
        return Err(SandboxViolation::new(
            SandboxViolationKind::UncOrDevicePath,
            format!("UNC or device path forbidden: {raw}"),
        ));
    }

    let canon_root = fs::canonicalize(workspace_root).map_err(|err| {
        SandboxViolation::new(
            SandboxViolationKind::InvalidWorkspace,
            format!(
                "cannot canonicalize workspace root '{}': {err}",
                workspace_root.display()
            ),
        )
    })?;
    if !canon_root.is_dir() {
        return Err(SandboxViolation::new(
            SandboxViolationKind::InvalidWorkspace,
            format!(
                "workspace root is not a directory: {}",
                workspace_root.display()
            ),
        ));
    }

    let rel_str = if is_absolute_raw(&raw) {
        check_abs_components(&raw)?;
        strip_workspace_prefix(&raw, workspace_root, &canon_root).ok_or_else(|| {
            SandboxViolation::new(
                SandboxViolationKind::AbsolutePathOutsideWorkspace,
                format!("absolute path escapes workspace sandbox: {raw}"),
            )
        })?
    } else {
        check_rel_components(&raw)?;
        raw.into_owned()
    };

    let mut cur = canon_root.clone();
    let mut missing_seen = false;

    for segment in rel_str.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        cur.push(segment);
        if missing_seen {
            continue;
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let is_reparse = meta.file_type().is_symlink() || is_windows_reparse_point(&meta);
                let canon_cur = fs::canonicalize(&cur).map_err(|err| {
                    let kind = if is_reparse {
                        SandboxViolationKind::SymlinkOrJunctionEscape
                    } else {
                        SandboxViolationKind::InvalidWorkspace
                    };
                    SandboxViolation::new(
                        kind,
                        format!(
                            "failed to canonicalize path component '{}': {err}",
                            cur.display()
                        ),
                    )
                })?;
                if !path_starts_with_platform(&canon_cur, &canon_root) {
                    let kind = if is_reparse {
                        SandboxViolationKind::SymlinkOrJunctionEscape
                    } else {
                        SandboxViolationKind::AbsolutePathOutsideWorkspace
                    };
                    return Err(SandboxViolation::new(
                        kind,
                        format!(
                            "path component escapes workspace via link/junction: '{}'",
                            candidate.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if !allow_missing {
                    return Err(SandboxViolation::new(
                        SandboxViolationKind::InvalidWorkspace,
                        format!("path not found inside workspace: '{}'", candidate.display()),
                    ));
                }
                missing_seen = true;
            }
            Err(err) => {
                return Err(SandboxViolation::new(
                    SandboxViolationKind::InvalidWorkspace,
                    format!("cannot inspect path '{}': {err}", cur.display()),
                ));
            }
        }
    }

    if !missing_seen {
        let canon_final = fs::canonicalize(&cur).map_err(|err| {
            SandboxViolation::new(
                SandboxViolationKind::SymlinkOrJunctionEscape,
                format!("cannot canonicalize target '{}': {err}", cur.display()),
            )
        })?;
        if !path_starts_with_platform(&canon_final, &canon_root) {
            return Err(SandboxViolation::new(
                SandboxViolationKind::SymlinkOrJunctionEscape,
                format!(
                    "resolved target escapes workspace: '{}'",
                    candidate.display()
                ),
            ));
        }
        return Ok(canon_final);
    }

    // All existing ancestors already passed canonical containment checks.
    Ok(cur)
}

/// Validates a shell command against preflight sandbox policy rules before execution.
pub fn validate_command_policy(
    workspace_root: &Path,
    command: &str,
    profile: SandboxProfile,
) -> Result<(), SandboxViolation> {
    if command.contains('\0') {
        return Err(SandboxViolation::new(
            SandboxViolationKind::NullByte,
            "command contains NUL byte",
        ));
    }
    if command.trim().is_empty() {
        return Err(SandboxViolation::new(
            SandboxViolationKind::EmptyCommand,
            "command must not be empty",
        ));
    }
    #[cfg(target_os = "windows")]
    if command
        .trim_end_matches(['\r', '\n'])
        .contains(['\r', '\n'])
    {
        return Err(SandboxViolation::new(
            SandboxViolationKind::MultilineCommandUnsupported,
            "multiline commands containing embedded newline/CR are not supported by Windows cmd.exe /D /S /C; combine commands with '&&' on one line or write a workspace script with write_file and execute it",
        ));
    }
    if profile == SandboxProfile::Off {
        return Ok(());
    }

    let lower_slash = command.to_ascii_lowercase().replace('\\', "/");

    check_powershell_encoded_or_cradle(&lower_slash, command)?;
    check_dangerous_living_off_the_land(&lower_slash)?;

    let segments = tokenize_shell_segments(command);
    for seg in &segments {
        check_segment_command_policy(seg, workspace_root, profile)?;
    }

    // Also inspect unquoted raw command markers for credential stores / dangerous paths.
    check_dangerous_paths_and_credentials(&lower_slash)?;

    Ok(())
}

fn check_powershell_encoded_or_cradle(
    lower_slash: &str,
    raw_command: &str,
) -> Result<(), SandboxViolation> {
    if lower_slash.contains("frombase64string") {
        return Err(SandboxViolation::new(
            SandboxViolationKind::PowerShellEncodedCommand,
            "Base64 decoding cradle (FromBase64String) is blocked by sandbox policy",
        ));
    }

    let has_iex = contains_word_ci(lower_slash, "iex") || lower_slash.contains("invoke-expression");
    let has_download = lower_slash.contains("downloadstring")
        || lower_slash.contains("downloadfile")
        || lower_slash.contains("net.webclient")
        || lower_slash.contains("invoke-webrequest")
        || contains_word_ci(lower_slash, "iwr")
        || contains_word_ci(lower_slash, "irm");
    if has_iex && has_download {
        return Err(SandboxViolation::new(
            SandboxViolationKind::PowerShellEncodedCommand,
            "PowerShell download-and-execute cradle (IEX + web fetch) is blocked",
        ));
    }

    for seg in tokenize_shell_segments(raw_command) {
        let mut saw_ps = false;
        for tok in seg {
            let clean = strip_wrapping_quotes(&tok).to_ascii_lowercase();
            let base = clean.rsplit(['/', '\\']).next().unwrap_or(&clean);
            if POWERSHELL_BINARIES.contains(&base) {
                saw_ps = true;
                continue;
            }
            if saw_ps && POWERSHELL_ENCODED_FLAGS.contains(&clean.as_str()) {
                return Err(SandboxViolation::new(
                    SandboxViolationKind::PowerShellEncodedCommand,
                    format!("PowerShell encoded command flag '{tok}' is blocked"),
                ));
            }
        }
    }

    Ok(())
}

fn check_dangerous_living_off_the_land(lower_slash: &str) -> Result<(), SandboxViolation> {
    let patterns = [
        ("certutil", "-urlcache"),
        ("certutil", "/urlcache"),
        ("bitsadmin", "/transfer"),
        ("reg", " save "),
        ("reg", " export "),
        ("schtasks", "/create"),
    ];
    for (bin, flag) in patterns {
        if contains_word_ci(lower_slash, bin) && lower_slash.contains(flag) {
            return Err(SandboxViolation::new(
                SandboxViolationKind::DangerousSystemPath,
                format!("high-risk system utility pattern '{bin} {flag}' is blocked"),
            ));
        }
    }
    if contains_word_ci(lower_slash, "mshta") {
        return Err(SandboxViolation::new(
            SandboxViolationKind::DangerousSystemPath,
            "mshta execution is blocked by sandbox policy",
        ));
    }
    Ok(())
}

fn check_dangerous_paths_and_credentials(lower_slash: &str) -> Result<(), SandboxViolation> {
    for marker in WINDOWS_DANGEROUS_PATHS {
        if lower_slash.contains(marker) {
            return Err(SandboxViolation::new(
                SandboxViolationKind::DangerousSystemPath,
                format!("dangerous system path reference blocked: {marker}"),
            ));
        }
    }
    for marker in UNIX_DANGEROUS_PATHS {
        if lower_slash.contains(marker) {
            return Err(SandboxViolation::new(
                SandboxViolationKind::DangerousSystemPath,
                format!("dangerous system path reference blocked: {marker}"),
            ));
        }
    }
    for marker in CREDENTIAL_STORE_MARKERS {
        if lower_slash.contains(marker) {
            return Err(SandboxViolation::new(
                SandboxViolationKind::CredentialStoreAccess,
                format!("sensitive credential store reference blocked: {marker}"),
            ));
        }
    }
    Ok(())
}

fn check_segment_command_policy(
    tokens: &[String],
    workspace_root: &Path,
    profile: SandboxProfile,
) -> Result<(), SandboxViolation> {
    if tokens.is_empty() {
        return Ok(());
    }

    // Check command-position network exfiltration tools under WorkspaceStrict.
    if matches!(
        profile,
        SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
    ) {
        let mut idx = 0usize;
        while idx < tokens.len() {
            let clean = strip_wrapping_quotes(&tokens[idx]).to_ascii_lowercase();
            let base = clean.rsplit(['/', '\\']).next().unwrap_or(&clean);
            if SHELL_WRAPPERS.contains(&base) {
                idx += 1;
                while idx < tokens.len() {
                    let next_clean = strip_wrapping_quotes(&tokens[idx]).to_ascii_lowercase();
                    if matches!(next_clean.as_str(), "/c" | "-c" | "-command" | "-noprofile") {
                        idx += 1;
                        continue;
                    }
                    break;
                }
                continue;
            }
            if STRICT_BLOCKED_NETWORK_CMDS.contains(&base) {
                return Err(SandboxViolation::new(
                    SandboxViolationKind::RestrictedNetworkCommand,
                    format!("network command '{base}' is blocked under workspace_strict"),
                ));
            }
            break;
        }
    }

    let canon_root = fs::canonicalize(workspace_root).ok();

    for raw_tok in tokens {
        let tok = strip_wrapping_quotes(raw_tok);
        let tok = tok
            .trim_start_matches(['>', '<', '@'])
            .trim_end_matches(['>', '<']);
        if tok.is_empty() {
            continue;
        }

        // Handle key=value arguments by inspecting the value portion as well.
        let candidate_vals: Vec<&str> = match tok.split_once('=') {
            Some((_, v)) if !v.is_empty() => vec![tok, strip_wrapping_quotes(v)],
            _ => vec![tok],
        };

        for val in candidate_vals {
            if val.is_empty() {
                continue;
            }
            if is_unc_or_device_path(val) {
                return Err(SandboxViolation::new(
                    SandboxViolationKind::UncOrDevicePath,
                    format!("UNC or device path forbidden in command: {val}"),
                ));
            }

            if val.contains("..") && escapes_relative_depth(val) {
                return Err(SandboxViolation::new(
                    SandboxViolationKind::PathTraversal,
                    format!("relative path traversal escapes workspace: {val}"),
                ));
            }

            if matches!(
                profile,
                SandboxProfile::WorkspaceStrict | SandboxProfile::ContainerStrict
            ) {
                let lower = val.to_ascii_lowercase().replace('\\', "/");
                if SAFE_ABSOLUTE_PATHS.contains(&lower.as_str()) {
                    continue;
                }
                if is_url_like(&lower) {
                    continue;
                }
                if is_likely_absolute_command_path(val) {
                    let inside = canon_root
                        .as_deref()
                        .and_then(|cr| strip_workspace_prefix(val, workspace_root, cr))
                        .is_some();
                    if !inside {
                        return Err(SandboxViolation::new(
                            SandboxViolationKind::AbsolutePathOutsideWorkspace,
                            format!(
                                "absolute path outside workspace forbidden under workspace_strict: {val}"
                            ),
                        ));
                    }
                }
            }
        }
    }

    Ok(())
}

fn check_rel_components(raw: &str) -> Result<(), SandboxViolation> {
    for segment in raw.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(SandboxViolation::new(
                SandboxViolationKind::PathTraversal,
                format!("parent directory traversal forbidden: {raw}"),
            ));
        }
        if segment.contains(':') {
            return Err(SandboxViolation::new(
                SandboxViolationKind::AlternateDataStream,
                format!("NTFS alternate data stream or colon forbidden: {raw}"),
            ));
        }
        if is_reserved_dos_device_name(segment) {
            return Err(SandboxViolation::new(
                SandboxViolationKind::ReservedDeviceName,
                format!("reserved DOS device name forbidden: {segment}"),
            ));
        }
    }
    Ok(())
}

fn check_abs_components(raw: &str) -> Result<(), SandboxViolation> {
    let after_drive = if has_windows_drive_prefix(raw) {
        &raw[2..]
    } else {
        raw
    };
    for segment in after_drive.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(SandboxViolation::new(
                SandboxViolationKind::PathTraversal,
                format!("parent directory traversal forbidden: {raw}"),
            ));
        }
        if segment.contains(':') {
            return Err(SandboxViolation::new(
                SandboxViolationKind::AlternateDataStream,
                format!("NTFS alternate data stream or colon forbidden: {raw}"),
            ));
        }
        if is_reserved_dos_device_name(segment) {
            return Err(SandboxViolation::new(
                SandboxViolationKind::ReservedDeviceName,
                format!("reserved DOS device name forbidden: {segment}"),
            ));
        }
    }
    Ok(())
}

fn is_unc_or_device_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with(r"\\?\")
        || trimmed.starts_with(r"\\.\")
        || trimmed.starts_with("//?/")
        || trimmed.starts_with("//./")
        || (trimmed.starts_with(r"\\") && trimmed.len() > 2 && !trimmed[2..].starts_with(' '))
}

fn is_absolute_raw(raw: &str) -> bool {
    let trimmed = raw.trim();
    Path::new(trimmed).is_absolute()
        || has_windows_drive_prefix(trimmed)
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
}

fn is_reserved_dos_device_name(segment: &str) -> bool {
    let trimmed = segment.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let upper = stem.to_ascii_uppercase();
    DOS_DEVICE_NAMES.contains(&upper.as_str())
}

fn is_windows_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn strip_verbatim_prefix(s: &str) -> &str {
    s.strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix("//?/"))
        .unwrap_or(s)
}

fn normalize_for_compare(s: &str) -> String {
    let stripped = strip_verbatim_prefix(s).replace('\\', "/");
    let trimmed = stripped.trim_end_matches('/');
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

fn strip_workspace_prefix(raw: &str, workspace_root: &Path, canon_root: &Path) -> Option<String> {
    let norm_raw_slash = strip_verbatim_prefix(raw).replace('\\', "/");
    let norm_raw_cmp = if cfg!(windows) {
        norm_raw_slash.to_ascii_lowercase()
    } else {
        norm_raw_slash.clone()
    };

    for root in [canon_root, workspace_root] {
        let root_cmp = normalize_for_compare(&root.to_string_lossy());
        if root_cmp.is_empty() {
            continue;
        }
        if norm_raw_cmp == root_cmp {
            return Some(String::new());
        }
        if let Some(rest) = norm_raw_cmp.strip_prefix(&root_cmp)
            && rest.starts_with('/')
        {
            let original_rest = &norm_raw_slash[root_cmp.len() + 1..];
            return Some(original_rest.to_string());
        }
    }
    None
}

fn path_starts_with_platform(path: &Path, prefix: &Path) -> bool {
    #[cfg(windows)]
    {
        let p_norm = normalize_for_compare(&path.to_string_lossy());
        let pre_norm = normalize_for_compare(&prefix.to_string_lossy());
        if p_norm == pre_norm {
            return true;
        }
        p_norm
            .strip_prefix(&pre_norm)
            .is_some_and(|rest| rest.starts_with('/'))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(prefix)
    }
}

fn escapes_relative_depth(val: &str) -> bool {
    let mut depth: i64 = 0;
    let normalized = val.replace('\\', "/");
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            depth -= 1;
            if depth < 0 {
                return true;
            }
        } else {
            depth += 1;
        }
    }
    false
}

fn is_url_like(lower_slash: &str) -> bool {
    lower_slash.starts_with("http://")
        || lower_slash.starts_with("https://")
        || lower_slash.starts_with("ftp://")
        || lower_slash.starts_with("file://")
}

fn is_likely_absolute_command_path(val: &str) -> bool {
    if has_windows_drive_prefix(val) {
        return true;
    }
    if !val.starts_with('/') {
        return false;
    }
    let lower = val.to_ascii_lowercase().replace('\\', "/");
    if lower.len() >= 2 && lower[1..].contains('/') {
        // Avoid treating cmd flags like /a/b only if short? Real Unix paths have top-level dirs.
        return UNIX_TOP_LEVEL_DIRS
            .iter()
            .any(|dir| lower == *dir || lower.starts_with(&format!("{dir}/")));
    }
    UNIX_TOP_LEVEL_DIRS.iter().any(|dir| lower == *dir)
}

fn tokenize_shell_segments(command: &str) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let mut current_seg = Vec::new();
    let mut current_tok = String::new();
    let mut quote: Option<char> = None;
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            current_tok.push(ch);
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }

        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                current_tok.push(ch);
                i += 1;
            }
            ';' | '|' | '&' | '\n' | '\r' | '(' | ')' | '`' => {
                if !current_tok.is_empty() {
                    current_seg.push(std::mem::take(&mut current_tok));
                }
                if !current_seg.is_empty() {
                    segments.push(std::mem::take(&mut current_seg));
                }
                i += 1;
            }
            '$' if i + 1 < chars.len() && chars[i + 1] == '(' => {
                if !current_tok.is_empty() {
                    current_seg.push(std::mem::take(&mut current_tok));
                }
                if !current_seg.is_empty() {
                    segments.push(std::mem::take(&mut current_seg));
                }
                i += 2;
            }
            c if c.is_whitespace() => {
                if !current_tok.is_empty() {
                    current_seg.push(std::mem::take(&mut current_tok));
                }
                i += 1;
            }
            _ => {
                current_tok.push(ch);
                i += 1;
            }
        }
    }

    if !current_tok.is_empty() {
        current_seg.push(current_tok);
    }
    if !current_seg.is_empty() {
        segments.push(current_seg);
    }
    segments
}

fn strip_wrapping_quotes(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

fn contains_word_ci(haystack_lower: &str, needle_lower: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let nlen = needle_lower.len();
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(needle_lower) {
        let pos = start + rel;
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_';
        let end = pos + nlen;
        let right_ok =
            end == bytes.len() || !bytes[end].is_ascii_alphanumeric() && bytes[end] != b'_';
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

/// Validates that a `Path` contains no parent traversal or prefix escapes syntactically.
#[must_use]
pub fn has_traversal_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benign_commands_pass_policy() {
        let ws = std::env::temp_dir();
        for cmd in [
            "echo hello_world",
            "ping -n 30 127.0.0.1 >nul",
            "sleep 30",
            "for /L %i in (1,1,3000) do @echo line_%i",
            "pwsh -NoProfile -Command \"Write-Output ok\"",
            "type sub/../ok.txt",
        ] {
            assert!(
                validate_command_policy(&ws, cmd, SandboxProfile::WorkspaceStrict).is_ok(),
                "expected benign command to pass: {cmd}"
            );
        }
    }

    #[test]
    fn dos_device_names_rejected() {
        assert!(is_reserved_dos_device_name("NUL"));
        assert!(is_reserved_dos_device_name("nul.txt"));
        assert!(is_reserved_dos_device_name("COM1"));
        assert!(is_reserved_dos_device_name("lpt9.log"));
        assert!(!is_reserved_dos_device_name("normal.txt"));
        assert!(!is_reserved_dos_device_name("console.rs"));
    }
}
