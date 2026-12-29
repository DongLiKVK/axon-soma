use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Child, Command, Stdio};

#[cfg(windows)]
use super::find_in_path;
#[cfg(windows)]
use super::windows_icon_cs::WINDOWS_ICON_WATCHER_CS;
#[cfg(windows)]
use super::windows_icon_script::WINDOWS_ICON_WATCHER_SCRIPT;
use crate::DesktopError;

/// Filename of the cached native Windows icon watcher compiled into `profile_dir`.
pub const WINDOWS_ICON_WATCHER_EXE_NAME: &str = "axon-soma-icon-watcher-v3.exe";

/// Explicit Windows taskbar AppUserModelID applied to Axon Soma windows and watcher process.
pub const WINDOWS_APP_USER_MODEL_ID: &str = "Axon.Soma.Desktop";

/// Fast-phase poll interval while waiting for the first app window handle.
pub const WATCHER_POLL_FAST_MS: u64 = 16;

/// Maximum elapsed duration (ms) spent in the fast discovery phase before backing off.
pub const WATCHER_POLL_FAST_WINDOW_MS: u64 = 600;

/// Warm-phase poll interval while the window settles DPI/icon/AUMID properties.
pub const WATCHER_POLL_WARM_MS: u64 = 120;

/// Elapsed duration (ms) after which polling drops to the low-overhead idle cadence.
pub const WATCHER_POLL_WARM_WINDOW_MS: u64 = 3_500;

/// Idle-phase poll interval once the window is visible and past the warmup window.
pub const WATCHER_POLL_IDLE_MS: u64 = 1_500;

/// Maximum time (ms) the watcher waits to discover a target window before exiting.
pub const WATCHER_DISCOVERY_TIMEOUT_MS: u64 = 15_000;

/// Backend chosen for the optional Windows icon/AUMID watcher sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsWatcherBackend {
    CompiledCSharp,
    PowerShellFallback,
    Disabled,
}

/// Computes the watcher poll sleep duration (ms) with tiered backoff.
#[must_use]
pub const fn windows_watcher_poll_delay_ms(elapsed_ms: u64, has_visible_window: bool) -> u64 {
    if !has_visible_window && elapsed_ms < WATCHER_POLL_FAST_WINDOW_MS {
        WATCHER_POLL_FAST_MS
    } else if elapsed_ms < WATCHER_POLL_WARM_WINDOW_MS {
        WATCHER_POLL_WARM_MS
    } else {
        WATCHER_POLL_IDLE_MS
    }
}

/// Selects the watcher backend given availability of `csc.exe` and PowerShell.
#[must_use]
pub const fn resolve_windows_watcher_backend(
    csc_available: bool,
    powershell_available: bool,
) -> WindowsWatcherBackend {
    if csc_available {
        WindowsWatcherBackend::CompiledCSharp
    } else if powershell_available {
        WindowsWatcherBackend::PowerShellFallback
    } else {
        WindowsWatcherBackend::Disabled
    }
}

/// Returns the expected path of the cached native Windows icon watcher inside `profile_dir`.
#[must_use]
pub fn windows_icon_watcher_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(WINDOWS_ICON_WATCHER_EXE_NAME)
}

/// Writes the embedded multi-DPI `icon.ico` into `profile_dir` if missing or changed.
pub fn write_app_icon_file(profile_dir: &Path) -> Result<PathBuf, DesktopError> {
    std::fs::create_dir_all(profile_dir).map_err(|err| DesktopError::Io(err.to_string()))?;
    let icon_path = profile_dir.join("axon-soma-app.ico");
    let expected = crate::assets::app_icon_ico();
    let up_to_date = std::fs::read(&icon_path).is_ok_and(|existing| existing == expected);
    if !up_to_date {
        std::fs::write(&icon_path, expected).map_err(|err| DesktopError::Io(err.to_string()))?;
    }
    Ok(icon_path)
}

#[cfg(windows)]
pub(super) fn write_blank_titlebar_icon_file(profile_dir: &Path) -> Result<PathBuf, DesktopError> {
    std::fs::create_dir_all(profile_dir).map_err(|err| DesktopError::Io(err.to_string()))?;
    let icon_path = profile_dir.join("axon-soma-titlebar-blank.ico");
    let expected = crate::assets::blank_titlebar_ico();
    let up_to_date = std::fs::read(&icon_path).is_ok_and(|existing| existing == expected);
    if !up_to_date {
        std::fs::write(&icon_path, expected).map_err(|err| DesktopError::Io(err.to_string()))?;
    }
    Ok(icon_path)
}

#[cfg(windows)]
static COMPILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
fn default_helper_cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        .map_or_else(
            || std::env::temp_dir().join("axon-soma-helpers"),
            |base| base.join("AxonSoma").join("helpers"),
        )
}

#[cfg(windows)]
fn is_reparse_or_symlink(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        }
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

#[cfg(windows)]
fn is_safe_regular_file(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_file()
            && !meta.file_type().is_symlink()
            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0
    })
}

#[cfg(windows)]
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

#[cfg(windows)]
fn ensure_windows_icon_watcher_exe(cache_dir: &Path) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::time::{SystemTime, UNIX_EPOCH};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if !is_safe_helper_dir_chain(cache_dir) {
        return None;
    }
    let final_path = cache_dir.join(WINDOWS_ICON_WATCHER_EXE_NAME);
    if is_reparse_or_symlink(&final_path) {
        return None;
    }
    if final_path.exists() {
        return is_safe_regular_file(&final_path).then_some(final_path);
    }

    let _guard = COMPILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !is_safe_helper_dir_chain(cache_dir) || is_reparse_or_symlink(&final_path) {
        return None;
    }
    if final_path.exists() {
        return is_safe_regular_file(&final_path).then_some(final_path);
    }

    let csc_candidates = [
        r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
        r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
    ];
    let csc = csc_candidates.iter().map(Path::new).find(|p| p.is_file())?;
    std::fs::create_dir_all(cache_dir).ok()?;
    if !is_safe_helper_dir_chain(cache_dir)
        || !std::fs::symlink_metadata(cache_dir).is_ok_and(|m| m.file_type().is_dir())
    {
        return None;
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let nonce = format!("{}-{stamp}", std::process::id());
    let cs_path = cache_dir.join(format!("axon-soma-icon-watcher-{nonce}.cs"));
    let tmp_exe = cache_dir.join(format!("axon-soma-icon-watcher-{nonce}.tmp.exe"));
    if tmp_exe.exists() || is_reparse_or_symlink(&tmp_exe) {
        return None;
    }
    let mut cs_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&cs_path)
        .ok()?;
    if cs_file
        .write_all(WINDOWS_ICON_WATCHER_CS.as_bytes())
        .is_err()
    {
        drop(cs_file);
        let _ = std::fs::remove_file(&cs_path);
        return None;
    }
    drop(cs_file);

    const CSC_COMPILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
    const CSC_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

    let status = Command::new(csc)
        .args([
            "/nologo",
            "/optimize+",
            "/target:winexe",
            "/reference:System.Management.dll",
        ])
        .arg(format!("/out:{}", tmp_exe.display()))
        .arg(&cs_path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
        .and_then(|mut child| {
            let deadline = std::time::Instant::now() + CSC_COMPILE_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(exit)) => return Some(exit),
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return None;
                        }
                        std::thread::sleep(CSC_POLL_INTERVAL);
                    }
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                }
            }
        });
    let _ = std::fs::remove_file(&cs_path);

    if matches!(status, Some(s) if s.success())
        && is_safe_regular_file(&tmp_exe)
        && !is_reparse_or_symlink(&final_path)
    {
        if std::fs::rename(&tmp_exe, &final_path).is_ok() {
            return is_safe_regular_file(&final_path).then_some(final_path);
        }
        let _ = std::fs::remove_file(&tmp_exe);
        return is_safe_regular_file(&final_path).then_some(final_path);
    }
    let _ = std::fs::remove_file(&tmp_exe);
    None
}

#[cfg(windows)]
fn detect_powershell_exe() -> Option<PathBuf> {
    if let Some(found) = find_in_path("powershell.exe") {
        return Some(found);
    }
    if let Some(found) = find_in_path("pwsh.exe") {
        return Some(found);
    }
    let system_ps = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
    system_ps.is_file().then_some(system_ps)
}

#[cfg(windows)]
pub(super) fn prewarm_windows_icon_watcher(ico_path: &Path, profile_dir: &Path) -> Option<Child> {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::sync::mpsc;
    use std::time::Duration;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let cache_dir = default_helper_cache_dir();
    let exe = ensure_windows_icon_watcher_exe(&cache_dir)?;
    if !is_safe_regular_file(&exe) {
        return None;
    }
    let small_ico_path =
        write_blank_titlebar_icon_file(profile_dir).unwrap_or_else(|_| ico_path.to_path_buf());
    let mut watcher = Command::new(&exe)
        .env("SOMA_ICON_PATH", ico_path)
        .env("SOMA_SMALL_ICON_PATH", &small_ico_path)
        .env("SOMA_APP_USER_MODEL_ID", WINDOWS_APP_USER_MODEL_ID)
        .env("SOMA_ICON_PROFILE", profile_dir)
        .env("SOMA_ICON_PARENT_PID", std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let stdout = watcher.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let ok = BufReader::new(stdout).read_line(&mut line).is_ok()
            && line.trim().eq_ignore_ascii_case("READY");
        let _ = tx.send(ok);
    });

    if matches!(rx.recv_timeout(Duration::from_millis(800)), Ok(true)) {
        Some(watcher)
    } else {
        let _ = watcher.kill();
        None
    }
}

#[cfg(windows)]
pub(super) fn spawn_windows_icon_watcher(
    ico_path: &Path,
    profile_dir: &Path,
    child_pid: u32,
) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // Silent degradation: never block or fail launch when PowerShell is unavailable.
    let Some(ps_exe) = detect_powershell_exe() else {
        return false;
    };
    let small_ico_path =
        write_blank_titlebar_icon_file(profile_dir).unwrap_or_else(|_| ico_path.to_path_buf());
    Command::new(ps_exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            WINDOWS_ICON_WATCHER_SCRIPT,
        ])
        .env("SOMA_ICON_PATH", ico_path)
        .env("SOMA_SMALL_ICON_PATH", &small_ico_path)
        .env("SOMA_APP_USER_MODEL_ID", WINDOWS_APP_USER_MODEL_ID)
        .env("SOMA_ICON_PROFILE", profile_dir)
        .env("SOMA_ICON_CHILD_PID", child_pid.to_string())
        .env("SOMA_ICON_PARENT_PID", std::process::id().to_string())
        .env("NO_COLOR", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_icon_watcher_cs_contains_aumid_and_backoff_and_compiles() {
        assert!(WINDOWS_ICON_WATCHER_CS.contains("SHGetPropertyStoreForWindow"));
        assert!(WINDOWS_ICON_WATCHER_CS.contains("SetCurrentProcessExplicitAppUserModelID"));
        assert!(WINDOWS_ICON_WATCHER_CS.contains("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"));
        assert!(!WINDOWS_ICON_WATCHER_CS.contains("Thread.Sleep(inBlitz ? 8"));
        assert!(WINDOWS_ICON_WATCHER_SCRIPT.contains("SHGetPropertyStoreForWindow"));
        assert!(WINDOWS_ICON_WATCHER_SCRIPT.contains("SetCurrentProcessExplicitAppUserModelID"));

        let cache = default_helper_cache_dir();
        assert!(cache.is_absolute());

        let csc_exists = [
            r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
            r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
        ]
        .iter()
        .any(|p| Path::new(p).is_file());
        if csc_exists {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let exe = ensure_windows_icon_watcher_exe(tmp.path())
                .expect("WINDOWS_ICON_WATCHER_CS must compile with csc.exe");
            assert!(is_safe_regular_file(&exe));
        }
    }
}
