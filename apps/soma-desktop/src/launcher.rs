use std::env;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::{
    DesktopError, OpenTuiResponse, TuiSpawner, parse_loopback_http_url, validate_desktop_session_id,
};

/// Launch specification for a borderless native Chromium/Edge app window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWindowSpec {
    pub url: String,
    pub profile_dir: PathBuf,
    pub width: u32,
    pub height: u32,
}

impl AppWindowSpec {
    /// Builds command-line arguments for launching Edge or Chrome in app-window mode.
    #[must_use]
    pub fn build_args(&self) -> Vec<String> {
        let profile = normalize_profile_dir(&self.profile_dir);
        vec![
            format!("--app={}", self.url),
            format!("--window-size={},{}", self.width, self.height),
            format!("--user-data-dir={}", profile.display()),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-extensions".to_string(),
            "--disable-component-extensions-with-background-pages".to_string(),
            "--disable-default-apps".to_string(),
            "--disable-sync".to_string(),
            "--disable-features=Translate,msEdgeSidebarV2".to_string(),
            "--disable-background-mode".to_string(),
        ]
    }
}

fn normalize_profile_dir(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    #[cfg(windows)]
    {
        let raw = abs.to_string_lossy();
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    abs
}

/// Detects an installed Edge or Chromium executable suitable for `--app=` window mode.
#[must_use]
pub fn detect_app_shell() -> Option<(String, PathBuf)> {
    let candidates: &[(&str, &str)] = if cfg!(windows) {
        &[
            (
                "edge-app",
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            ),
            (
                "edge-app",
                r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            ),
            (
                "chrome-app",
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            ),
            (
                "chrome-app",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            ),
        ]
    } else if cfg!(target_os = "macos") {
        &[
            (
                "edge-app",
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            ),
            (
                "chrome-app",
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            ),
        ]
    } else {
        &[]
    };

    for (kind, path) in candidates {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(((*kind).to_string(), p));
        }
    }

    let path_names: &[(&str, &str)] = if cfg!(windows) {
        &[("edge-app", "msedge.exe"), ("chrome-app", "chrome.exe")]
    } else {
        &[
            ("edge-app", "microsoft-edge"),
            ("chrome-app", "google-chrome"),
            ("chromium-app", "chromium"),
            ("chromium-app", "chromium-browser"),
        ]
    };
    for (kind, bin) in path_names {
        if let Some(found) = find_in_path(bin) {
            return Some(((*kind).to_string(), found));
        }
    }
    None
}

/// Launches the detected desktop app-window shell for `spec` and returns `(kind, child)`.
pub fn launch_app_window_child(spec: &AppWindowSpec) -> Result<(String, Child), DesktopError> {
    parse_loopback_http_url(&spec.url)?;
    let (kind, exe) = detect_app_shell().ok_or_else(|| {
        DesktopError::Launcher(
            "no Edge/Chrome app-window runtime detected; re-run with --no-launch and open the URL manually".to_string(),
        )
    })?;
    let profile_dir = normalize_profile_dir(&spec.profile_dir);
    std::fs::create_dir_all(&profile_dir).map_err(|err| DesktopError::Io(err.to_string()))?;
    let child = Command::new(&exe)
        .args(spec.build_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            DesktopError::Launcher(format!("failed to launch {}: {err}", exe.display()))
        })?;
    Ok((kind, child))
}

/// Launches the detected desktop app-window shell for `spec`.
pub fn launch_app_window(spec: &AppWindowSpec) -> Result<String, DesktopError> {
    launch_app_window_child(spec).map(|(kind, _)| kind)
}

/// Resolves the sibling `soma-tui` binary next to the current executable or on `PATH`.
#[must_use]
pub fn detect_tui_binary() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "soma-tui.exe"
    } else {
        "soma-tui"
    };
    if let Ok(current) = env::current_exe()
        && let Some(dir) = current.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    find_in_path(exe_name)
}

fn format_tui_command_preview(bin: &Path, bridge_url: &str, session_id: &str) -> String {
    format!(
        "{} --bridge-url {} --session {}",
        bin.display(),
        bridge_url,
        session_id
    )
}

/// Production spawner that opens a real native terminal running `soma-tui`.
#[derive(Debug, Default)]
pub struct NativeTuiSpawner;

impl TuiSpawner for NativeTuiSpawner {
    fn spawn_tui(
        &self,
        bridge_url: &str,
        session_id: &str,
    ) -> Result<OpenTuiResponse, DesktopError> {
        let normalized_url = parse_loopback_http_url(bridge_url)?
            .as_str()
            .trim_end_matches('/')
            .to_string();
        validate_desktop_session_id(session_id)?;

        let bin = detect_tui_binary().unwrap_or_else(|| {
            PathBuf::from(if cfg!(windows) {
                "soma-tui.exe"
            } else {
                "soma-tui"
            })
        });
        let preview = format_tui_command_preview(&bin, &normalized_url, session_id);

        if !bin.is_file() && find_in_path(&bin.to_string_lossy()).is_none() {
            return Err(DesktopError::Launcher(format!(
                "native soma-tui binary not found (build it with `cargo build -p soma-tui`): {preview}"
            )));
        }

        spawn_terminal_for_tui(&bin, &normalized_url, session_id)?;
        Ok(OpenTuiResponse {
            ok: true,
            session_id: session_id.to_string(),
            bridge_url: normalized_url,
            command_preview: preview,
            spawned: true,
        })
    }

    fn tui_binary_detected(&self) -> bool {
        detect_tui_binary().is_some()
    }
}

#[cfg(windows)]
fn spawn_terminal_for_tui(
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
) -> Result<(), DesktopError> {
    if let Some(wt) = find_in_path("wt.exe") {
        Command::new(wt)
            .args([
                "-w",
                "new",
                "--title",
                "Axon Soma TUI",
                "--",
                &bin.to_string_lossy(),
                "--bridge-url",
                bridge_url,
                "--session",
                session_id,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| DesktopError::Launcher(format!("failed to spawn wt.exe: {err}")))?;
        return Ok(());
    }

    Command::new("cmd.exe")
        .args([
            "/C",
            "start",
            "Axon Soma TUI",
            &bin.to_string_lossy(),
            "--bridge-url",
            bridge_url,
            "--session",
            session_id,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| DesktopError::Launcher(format!("failed to spawn terminal: {err}")))?;
    Ok(())
}

#[cfg(not(windows))]
fn spawn_terminal_for_tui(
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
) -> Result<(), DesktopError> {
    Command::new(bin)
        .args(["--bridge-url", bridge_url, "--session", session_id])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|err| DesktopError::Launcher(format!("failed to spawn soma-tui: {err}")))?;
    Ok(())
}

/// Non-spawning [`TuiSpawner`] used by `--check` and automated tests.
#[derive(Debug, Default)]
pub struct DryRunTuiSpawner;

impl TuiSpawner for DryRunTuiSpawner {
    fn spawn_tui(
        &self,
        bridge_url: &str,
        session_id: &str,
    ) -> Result<OpenTuiResponse, DesktopError> {
        let normalized_url = parse_loopback_http_url(bridge_url)?
            .as_str()
            .trim_end_matches('/')
            .to_string();
        validate_desktop_session_id(session_id)?;
        let bin = detect_tui_binary().unwrap_or_else(|| PathBuf::from("soma-tui"));
        Ok(OpenTuiResponse {
            ok: true,
            session_id: session_id.to_string(),
            bridge_url: normalized_url.clone(),
            command_preview: format_tui_command_preview(&bin, &normalized_url, session_id),
            spawned: false,
        })
    }

    fn tui_binary_detected(&self) -> bool {
        detect_tui_binary().is_some()
    }
}

fn find_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
