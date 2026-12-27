//! Feature-gated native desktop app-window launcher, Windows icon watcher, and `soma-tui` spawner.

#[cfg(feature = "tui-launcher")]
mod tui_spawner;
#[cfg(all(windows, feature = "chrome-shell"))]
mod windows_icon_cs;
#[cfg(all(windows, feature = "chrome-shell"))]
mod windows_icon_script;
#[cfg(feature = "chrome-shell")]
mod windows_icon_watcher;

#[cfg(feature = "tui-launcher")]
pub use tui_spawner::{
    DryRunTuiSpawner, LINUX_TERMINAL_CANDIDATES, NativeTuiSpawner, build_linux_terminal_command,
    build_macos_terminal_command, build_windows_terminal_command, detect_tui_binary,
    escape_applescript_string, resolve_linux_terminal_command, shell_single_quote,
};
#[cfg(feature = "chrome-shell")]
pub use windows_icon_watcher::{
    WATCHER_DISCOVERY_TIMEOUT_MS, WATCHER_POLL_FAST_MS, WATCHER_POLL_FAST_WINDOW_MS,
    WATCHER_POLL_IDLE_MS, WATCHER_POLL_WARM_MS, WATCHER_POLL_WARM_WINDOW_MS,
    WINDOWS_APP_USER_MODEL_ID, WINDOWS_ICON_WATCHER_EXE_NAME, WindowsWatcherBackend,
    resolve_windows_watcher_backend, windows_icon_watcher_path, windows_watcher_poll_delay_ms,
    write_app_icon_file,
};
#[cfg(all(windows, feature = "chrome-shell"))]
use windows_icon_watcher::{prewarm_windows_icon_watcher, spawn_windows_icon_watcher};

#[cfg(any(feature = "chrome-shell", feature = "tui-launcher"))]
use std::env;
#[cfg(feature = "chrome-shell")]
use std::path::Path;
#[cfg(any(feature = "chrome-shell", feature = "tui-launcher"))]
use std::path::PathBuf;
#[cfg(feature = "chrome-shell")]
use std::process::{Child, Command, Stdio};

#[cfg(feature = "chrome-shell")]
use crate::{DesktopError, parse_loopback_http_url};

/// Pure, testable description of an external process invocation.
#[cfg(any(feature = "chrome-shell", feature = "tui-launcher"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// Reports the detected shell label without pulling in `chrome-shell` code when disabled.
#[must_use]
pub fn detect_shell_metadata() -> (String, bool) {
    #[cfg(feature = "chrome-shell")]
    {
        match detect_app_shell() {
            Some((kind, _)) => (kind, true),
            None => ("browser-manual".to_string(), false),
        }
    }
    #[cfg(not(feature = "chrome-shell"))]
    {
        ("tauri-shell".to_string(), false)
    }
}

/// Shell kind returned when falling back to the operating system's default browser.
#[cfg(feature = "chrome-shell")]
pub const SYSTEM_BROWSER_SHELL_KIND: &str = "system-browser";

/// Target OS family used by pure command-construction helpers for cross-platform unit tests.
#[cfg(feature = "chrome-shell")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    Windows,
    MacOs,
    Linux,
}

#[cfg(feature = "chrome-shell")]
impl TargetPlatform {
    /// Returns the host platform compiled for the current binary.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

#[cfg(feature = "chrome-shell")]
fn validate_safe_browser_url(url: &str) -> Result<String, DesktopError> {
    let parsed = parse_loopback_http_url(url)?;
    let normalized = parsed.as_str().to_string();
    const FORBIDDEN: &[char] = &['&', '|', '<', '>', '^', '%', '"', ';', '`', '\r', '\n'];
    if normalized.chars().any(|ch| FORBIDDEN.contains(&ch)) {
        return Err(DesktopError::InvalidUrl(
            "URL contains forbidden shell metacharacters".to_string(),
        ));
    }
    Ok(normalized)
}

/// Builds the OS-default browser command for `platform` and validates loopback `http://`.
#[cfg(feature = "chrome-shell")]
pub fn build_system_browser_command_for(
    platform: TargetPlatform,
    url: &str,
) -> Result<LaunchCommandSpec, DesktopError> {
    let normalized = validate_safe_browser_url(url)?;
    Ok(match platform {
        TargetPlatform::Windows => LaunchCommandSpec {
            program: PathBuf::from("cmd.exe"),
            args: vec![
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                normalized,
            ],
        },
        TargetPlatform::MacOs => LaunchCommandSpec {
            program: PathBuf::from("open"),
            args: vec![normalized],
        },
        TargetPlatform::Linux => LaunchCommandSpec {
            program: PathBuf::from("xdg-open"),
            args: vec![normalized],
        },
    })
}

/// Builds the OS-default browser command for the current host platform.
#[cfg(feature = "chrome-shell")]
pub fn build_system_browser_command(url: &str) -> Result<LaunchCommandSpec, DesktopError> {
    build_system_browser_command_for(TargetPlatform::current(), url)
}

/// Resolves the final `(shell_kind, command)` launch plan, falling back to the system browser
/// when no dedicated Edge/Chrome/Chromium app-window runtime is detected.
#[cfg(feature = "chrome-shell")]
pub fn resolve_launch_plan(
    spec: &AppWindowSpec,
    detected_shell: Option<(String, PathBuf)>,
    platform: TargetPlatform,
) -> Result<(String, LaunchCommandSpec), DesktopError> {
    parse_loopback_http_url(&spec.url)?;
    if let Some((kind, exe)) = detected_shell {
        return Ok((
            kind,
            LaunchCommandSpec {
                program: exe,
                args: spec.build_args(),
            },
        ));
    }
    let fallback = build_system_browser_command_for(platform, &spec.url)?;
    Ok((SYSTEM_BROWSER_SHELL_KIND.to_string(), fallback))
}

/// Launch specification for a borderless native Chromium/Edge app window.
#[cfg(feature = "chrome-shell")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWindowSpec {
    pub url: String,
    pub profile_dir: PathBuf,
    pub width: u32,
    pub height: u32,
}

#[cfg(feature = "chrome-shell")]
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
            "--disable-background-timer-throttling".to_string(),
            "--disable-backgrounding-occluded-windows".to_string(),
            "--disable-renderer-backgrounding".to_string(),
        ]
    }
}

#[cfg(feature = "chrome-shell")]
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
#[cfg(feature = "chrome-shell")]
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
/// When no Edge/Chrome/Chromium app-window runtime is found, falls back to the system default
/// browser and returns [`SYSTEM_BROWSER_SHELL_KIND`].
#[cfg(feature = "chrome-shell")]
pub fn launch_app_window_child(spec: &AppWindowSpec) -> Result<(String, Child), DesktopError> {
    parse_loopback_http_url(&spec.url)?;
    let Some((kind, exe)) = detect_app_shell() else {
        let fallback = build_system_browser_command(&spec.url)?;
        let child = Command::new(&fallback.program)
            .args(&fallback.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                DesktopError::Launcher(format!(
                    "failed to launch system browser ({}): {err}",
                    fallback.program.display()
                ))
            })?;
        return Ok((SYSTEM_BROWSER_SHELL_KIND.to_string(), child));
    };
    let profile_dir = normalize_profile_dir(&spec.profile_dir);
    std::fs::create_dir_all(&profile_dir).map_err(|err| DesktopError::Io(err.to_string()))?;
    let ico_path = write_app_icon_file(&profile_dir).ok();
    #[cfg(windows)]
    let prewarmed_watcher = ico_path
        .as_deref()
        .and_then(|ico| prewarm_windows_icon_watcher(ico, &profile_dir));
    let child = match Command::new(&exe)
        .args(spec.build_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            #[cfg(windows)]
            if let Some(mut watcher) = prewarmed_watcher {
                let _ = watcher.kill();
            }
            return Err(DesktopError::Launcher(format!(
                "failed to launch {}: {err}",
                exe.display()
            )));
        }
    };
    #[cfg(windows)]
    if let Some(ico) = ico_path {
        if let Some(mut watcher) = prewarmed_watcher {
            use std::io::Write;
            if let Some(mut stdin) = watcher.stdin.take() {
                let _ = writeln!(stdin, "{}", child.id());
                let _ = stdin.flush();
            }
            drop(watcher);
        } else {
            let _ = spawn_windows_icon_watcher(&ico, &profile_dir, child.id());
        }
    }
    #[cfg(not(windows))]
    let _ = ico_path;
    Ok((kind, child))
}

/// Launches the detected desktop app-window shell for `spec`.
#[cfg(feature = "chrome-shell")]
pub fn launch_app_window(spec: &AppWindowSpec) -> Result<String, DesktopError> {
    launch_app_window_child(spec).map(|(kind, _)| kind)
}

#[cfg(any(feature = "chrome-shell", feature = "tui-launcher"))]
pub(super) fn find_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
