use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Child, Command, Stdio};

#[cfg(windows)]
use super::windows_icon_cs::WINDOWS_ICON_WATCHER_CS;
#[cfg(windows)]
use super::windows_icon_script::WINDOWS_ICON_WATCHER_SCRIPT;
use crate::DesktopError;

/// Filename of the cached native Windows icon watcher compiled into `profile_dir`.
pub const WINDOWS_ICON_WATCHER_EXE_NAME: &str = "axon-soma-icon-watcher-v2.exe";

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
fn ensure_windows_icon_watcher_exe(profile_dir: &Path) -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let final_path = windows_icon_watcher_path(profile_dir);
    if final_path.is_file() {
        return Some(final_path);
    }

    let csc_candidates = [
        r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
        r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
    ];
    let csc = csc_candidates.iter().map(Path::new).find(|p| p.is_file())?;

    let nonce = std::process::id();
    let cs_path = profile_dir.join(format!("axon-soma-icon-watcher-{nonce}.cs"));
    let tmp_exe = profile_dir.join(format!("axon-soma-icon-watcher-{nonce}.tmp.exe"));
    if std::fs::write(&cs_path, WINDOWS_ICON_WATCHER_CS).is_err() {
        return None;
    }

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
        .status();
    let _ = std::fs::remove_file(&cs_path);

    if matches!(status, Ok(s) if s.success()) && tmp_exe.is_file() {
        if std::fs::rename(&tmp_exe, &final_path).is_ok() {
            return Some(final_path);
        }
        let _ = std::fs::remove_file(&tmp_exe);
        if final_path.is_file() {
            return Some(final_path);
        }
    } else {
        let _ = std::fs::remove_file(&tmp_exe);
    }
    None
}

#[cfg(windows)]
pub(super) fn prewarm_windows_icon_watcher(ico_path: &Path, profile_dir: &Path) -> Option<Child> {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::sync::mpsc;
    use std::time::Duration;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe = ensure_windows_icon_watcher_exe(profile_dir)?;
    let small_ico_path =
        write_blank_titlebar_icon_file(profile_dir).unwrap_or_else(|_| ico_path.to_path_buf());
    let mut watcher = Command::new(&exe)
        .env("SOMA_ICON_PATH", ico_path)
        .env("SOMA_SMALL_ICON_PATH", &small_ico_path)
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
pub(super) fn spawn_windows_icon_watcher(ico_path: &Path, profile_dir: &Path, child_pid: u32) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let small_ico_path =
        write_blank_titlebar_icon_file(profile_dir).unwrap_or_else(|_| ico_path.to_path_buf());
    let _ = Command::new("powershell.exe")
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
        .env("SOMA_ICON_PROFILE", profile_dir)
        .env("SOMA_ICON_CHILD_PID", child_pid.to_string())
        .env("SOMA_ICON_PARENT_PID", std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
