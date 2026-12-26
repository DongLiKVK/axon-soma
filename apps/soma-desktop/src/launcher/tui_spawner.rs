use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{
    DesktopError, OpenTuiResponse, TuiSpawner, parse_loopback_http_url, validate_desktop_session_id,
};

use super::find_in_path;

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
