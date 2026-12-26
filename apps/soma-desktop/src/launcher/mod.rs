//! Native desktop app-window launcher, Windows icon watcher, and `soma-tui` spawner.

mod tui_spawner;
#[cfg(windows)]
mod windows_icon_cs;
#[cfg(windows)]
mod windows_icon_script;
mod windows_icon_watcher;

pub use tui_spawner::{DryRunTuiSpawner, NativeTuiSpawner, detect_tui_binary};
pub use windows_icon_watcher::{
    WINDOWS_ICON_WATCHER_EXE_NAME, windows_icon_watcher_path, write_app_icon_file,
};
#[cfg(windows)]
use windows_icon_watcher::{prewarm_windows_icon_watcher, spawn_windows_icon_watcher};

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::{DesktopError, parse_loopback_http_url};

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
            spawn_windows_icon_watcher(&ico, &profile_dir, child.id());
        }
    }
    #[cfg(not(windows))]
    let _ = ico_path;
    Ok((kind, child))
}

/// Launches the detected desktop app-window shell for `spec`.
pub fn launch_app_window(spec: &AppWindowSpec) -> Result<String, DesktopError> {
    launch_app_window_child(spec).map(|(kind, _)| kind)
}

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
