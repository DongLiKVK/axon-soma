#[cfg(target_os = "windows")]
use std::{
    io::{Error, ErrorKind, Read, Result as IoResult, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "windows")]
use super::windows_dpapi::CREATE_NO_WINDOW;
#[cfg(target_os = "windows")]
use crate::DesktopError;

#[cfg(target_os = "windows")]
const DPAPI_HELPER_EXE_NAME: &str = "axon-soma-dpapi-helper-v1.exe";
#[cfg(target_os = "windows")]
const CSC_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(target_os = "windows")]
pub(super) const DPAPI_RUN_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(target_os = "windows")]
static COMPILE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(target_os = "windows")]
fn read_pipe<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        buf
    })
}

#[cfg(target_os = "windows")]
pub(super) fn wait_output_with_timeout(mut child: Child, timeout: Duration) -> IoResult<Output> {
    let stdout = child.stdout.take().map(read_pipe);
    let stderr = child.stderr.take().map(read_pipe);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(
                ErrorKind::TimedOut,
                "DPAPI subprocess timed out",
            ));
        }
        thread::sleep(Duration::from_millis(15));
    };
    let out = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let err = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok(Output {
        status,
        stdout: out,
        stderr: err,
    })
}

#[cfg(target_os = "windows")]
const WINDOWS_DPAPI_HELPER_CS: &str = r#"using System;
using System.Security.Cryptography;
using System.Text;

internal static class AxonSomaDpapiHelper {
    private static int Main() {
        try {
            string raw = Console.In.ReadToEnd();
            if (raw == null) {
                return 2;
            }
            raw = raw.Trim();
            int nl = raw.IndexOf('\n');
            if (nl <= 0) {
                return 2;
            }
            string op = raw.Substring(0, nl).Trim();
            string b64 = raw.Substring(nl + 1).Trim();
            if (b64.Length == 0) {
                return 2;
            }
            byte[] input = Convert.FromBase64String(b64);
            byte[] entropy = Encoding.UTF8.GetBytes("axon-soma-dpapi-v1");
            byte[] output;
            if (op == "protect") {
                output = ProtectedData.Protect(input, entropy, DataProtectionScope.CurrentUser);
            } else if (op == "unprotect") {
                output = ProtectedData.Unprotect(input, entropy, DataProtectionScope.CurrentUser);
            } else {
                return 2;
            }
            Console.Out.Write(Convert.ToBase64String(output));
            return 0;
        } catch (Exception ex) {
            Console.Error.WriteLine(ex.Message);
            return 1;
        }
    }
}
"#;

#[cfg(target_os = "windows")]
pub(super) fn find_csc_exe() -> Option<&'static Path> {
    const CANDIDATES: &[&str] = &[
        r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
        r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
    ];
    CANDIDATES.iter().map(Path::new).find(|p| p.is_file())
}

#[cfg(target_os = "windows")]
fn default_helper_cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        .map_or_else(
            || std::env::temp_dir().join("axon-soma-helpers"),
            |base| base.join("AxonSoma").join("helpers"),
        )
}

#[cfg(target_os = "windows")]
fn is_reparse_or_symlink(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        }
        Err(err) => err.kind() != ErrorKind::NotFound,
    }
}

#[cfg(target_os = "windows")]
fn is_safe_regular_file(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_file()
            && !meta.file_type().is_symlink()
            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0
    })
}

#[cfg(target_os = "windows")]
fn is_safe_helper_dir_chain(dir: &Path) -> bool {
    if is_reparse_or_symlink(dir) {
        return false;
    }
    if dir.file_name().is_some_and(|n| n == "helpers")
        && let Some(parent) = dir.parent()
        && parent.file_name().is_some_and(|n| n == "AxonSoma")
        && is_reparse_or_symlink(parent)
    {
        return false;
    }
    true
}

#[cfg(target_os = "windows")]
pub(super) fn ensure_dpapi_helper_exe(_vault_dir: &Path) -> Option<PathBuf> {
    ensure_dpapi_helper_exe_in(&default_helper_cache_dir())
}

#[cfg(target_os = "windows")]
fn ensure_dpapi_helper_exe_in(cache_dir: &Path) -> Option<PathBuf> {
    if !is_safe_helper_dir_chain(cache_dir) {
        return None;
    }
    let helper_path = cache_dir.join(DPAPI_HELPER_EXE_NAME);
    if is_reparse_or_symlink(&helper_path) {
        return None;
    }
    if helper_path.exists() {
        return is_safe_regular_file(&helper_path).then_some(helper_path);
    }
    let _guard = COMPILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !is_safe_helper_dir_chain(cache_dir) || is_reparse_or_symlink(&helper_path) {
        return None;
    }
    if helper_path.exists() {
        return is_safe_regular_file(&helper_path).then_some(helper_path);
    }
    let csc = find_csc_exe()?;
    std::fs::create_dir_all(cache_dir).ok()?;
    if !is_safe_helper_dir_chain(cache_dir)
        || !std::fs::symlink_metadata(cache_dir).is_ok_and(|m| m.file_type().is_dir())
    {
        return None;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let cs_path = cache_dir.join(format!("axon-soma-dpapi-helper-{pid}-{stamp}.cs"));
    let tmp_exe = cache_dir.join(format!("axon-soma-dpapi-helper-{pid}-{stamp}.tmp.exe"));
    if tmp_exe.exists() || is_reparse_or_symlink(&tmp_exe) {
        return None;
    }
    let mut cs_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&cs_path)
        .ok()?;
    if cs_file
        .write_all(WINDOWS_DPAPI_HELPER_CS.as_bytes())
        .is_err()
    {
        drop(cs_file);
        let _ = std::fs::remove_file(&cs_path);
        return None;
    }
    drop(cs_file);
    let out_arg = format!("/out:{}", tmp_exe.display());
    let status = Command::new(csc)
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "/nologo",
            "/optimize+",
            "/target:exe",
            "/reference:System.Security.dll",
        ])
        .arg(&out_arg)
        .arg(&cs_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .and_then(|child| wait_output_with_timeout(child, CSC_TIMEOUT).map(|o| o.status));
    let _ = std::fs::remove_file(&cs_path);
    if !matches!(status, Ok(s) if s.success())
        || !is_safe_regular_file(&tmp_exe)
        || is_reparse_or_symlink(&helper_path)
    {
        let _ = std::fs::remove_file(&tmp_exe);
        return None;
    }
    if std::fs::rename(&tmp_exe, &helper_path).is_err() {
        let _ = std::fs::remove_file(&tmp_exe);
        return is_safe_regular_file(&helper_path).then_some(helper_path);
    }
    is_safe_regular_file(&helper_path).then_some(helper_path)
}

#[cfg(target_os = "windows")]
pub(super) fn run_dpapi_helper(
    helper_exe: &Path,
    op: &str,
    input_b64: &str,
) -> Result<String, DesktopError> {
    if !is_safe_regular_file(helper_exe) {
        return Err(DesktopError::Io(
            "refusing to execute unsafe DPAPI helper path".into(),
        ));
    }
    let mut child = Command::new(helper_exe)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DesktopError::Io(format!("failed to invoke DPAPI helper: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = format!("{op}\n{input_b64}");
        stdin
            .write_all(payload.as_bytes())
            .map_err(|e| DesktopError::Io(format!("failed to write DPAPI helper stdin: {e}")))?;
    }
    let out = wait_output_with_timeout(child, DPAPI_RUN_TIMEOUT)
        .map_err(|e| DesktopError::Io(format!("failed to wait for DPAPI helper: {e}")))?;
    if !out.status.success() {
        return Err(DesktopError::Io(format!(
            "Windows DPAPI helper failed (exit {:?})",
            out.status.code()
        )));
    }
    let out_b64 = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out_b64.is_empty() {
        return Err(DesktopError::Io(
            "Windows DPAPI helper returned empty output".into(),
        ));
    }
    Ok(out_b64)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::super::VAULT_FILE_NAME;
    use super::super::windows_dpapi::{
        DPAPI_SCHEME, WIN_DPAPI_PROTECT_SCRIPT, WIN_DPAPI_UNPROTECT_SCRIPT, delete_secret,
        load_secret, run_dpapi_script, save_secret,
    };
    use super::*;

    #[test]
    fn dpapi_helper_rejects_unsafe_paths_and_uses_isolated_cache_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing-helper.exe");
        assert!(!is_safe_regular_file(&missing));
        assert!(!is_safe_regular_file(dir.path()));
        assert!(run_dpapi_helper(&missing, "protect", "YQ==").is_err());

        let cache = default_helper_cache_dir();
        assert!(cache.is_absolute());
        assert_ne!(cache, dir.path());
    }

    #[test]
    fn dpapi_csharp_helper_and_powershell_are_byte_compatible() {
        if find_csc_exe().is_none() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = ensure_dpapi_helper_exe_in(dir.path()).expect("compile helper exe");
        assert!(is_safe_regular_file(&helper));
        let secret = b"mock-dpapi-cross-compat-secret-0123456789";
        let plain_b64 = axon_protocol::base64_encode(secret);

        let helper_ct = run_dpapi_helper(&helper, "protect", &plain_b64).expect("helper protect");
        let ps_pt = run_dpapi_script(WIN_DPAPI_UNPROTECT_SCRIPT, &helper_ct).expect("ps unprotect");
        assert_eq!(axon_protocol::base64_decode(&ps_pt).unwrap(), secret);

        let ps_ct = run_dpapi_script(WIN_DPAPI_PROTECT_SCRIPT, &plain_b64).expect("ps protect");
        let helper_pt = run_dpapi_helper(&helper, "unprotect", &ps_ct).expect("helper unprotect");
        assert_eq!(axon_protocol::base64_decode(&helper_pt).unwrap(), secret);

        let vault_path = dir.path().join(VAULT_FILE_NAME);
        let secret_str = std::str::from_utf8(secret).unwrap();
        assert_eq!(
            save_secret(&vault_path, "compat", secret_str).unwrap(),
            vec!["compat"]
        );
        let raw = std::fs::read_to_string(&vault_path).expect("read vault file");
        assert!(!raw.contains(secret_str) && raw.contains(DPAPI_SCHEME));
        assert_eq!(
            load_secret(&vault_path, "compat").unwrap().as_deref(),
            Some(secret_str)
        );
        assert!(delete_secret(&vault_path, "compat").unwrap().is_empty());
        assert_eq!(load_secret(&vault_path, "compat").unwrap(), None);
    }
}
