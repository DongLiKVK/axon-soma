use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{
    DesktopError, OpenTuiResponse, TuiSpawner, parse_loopback_http_url, validate_desktop_session_id,
};

#[cfg(unix)]
use super::reap_child_detached;
use super::{LaunchCommandSpec, find_in_path, is_executable_file};

/// Ordered list of Linux terminal emulators probed when opening `soma-tui`.
pub const LINUX_TERMINAL_CANDIDATES: &[&str] = &[
    "x-terminal-emulator",
    "gnome-terminal",
    "konsole",
    "alacritty",
    "kitty",
];

/// Wraps a POSIX shell argument in single quotes, escaping embedded single quotes.
#[must_use]
pub fn shell_single_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Escapes a string for embedding inside an AppleScript double-quoted literal.
#[must_use]
pub fn escape_applescript_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' | '\n' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

/// Constructs the Windows terminal launch command (`wt.exe` if available, else `cmd.exe /C start`).
#[must_use]
pub fn build_windows_terminal_command(
    wt_path: Option<&Path>,
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
) -> LaunchCommandSpec {
    if let Some(wt) = wt_path {
        return LaunchCommandSpec {
            program: wt.to_path_buf(),
            args: vec![
                "-w".to_string(),
                "new".to_string(),
                "--title".to_string(),
                "Axon Soma TUI".to_string(),
                "--".to_string(),
                bin.to_string_lossy().into_owned(),
                "--bridge-url".to_string(),
                bridge_url.to_string(),
                "--session".to_string(),
                session_id.to_string(),
            ],
        };
    }
    LaunchCommandSpec {
        program: PathBuf::from("cmd.exe"),
        args: vec![
            "/C".to_string(),
            "start".to_string(),
            "Axon Soma TUI".to_string(),
            bin.to_string_lossy().into_owned(),
            "--bridge-url".to_string(),
            bridge_url.to_string(),
            "--session".to_string(),
            session_id.to_string(),
        ],
    }
}

/// Constructs the macOS `osascript` command that opens `soma-tui` in Terminal.app.
#[must_use]
pub fn build_macos_terminal_command(
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
) -> LaunchCommandSpec {
    let shell_cmd = format!(
        "{} --bridge-url {} --session {}",
        shell_single_quote(&bin.to_string_lossy()),
        shell_single_quote(bridge_url),
        shell_single_quote(session_id),
    );
    let script = format!(
        "tell application \"Terminal\" to do script \"{}\"",
        escape_applescript_string(&shell_cmd),
    );
    LaunchCommandSpec {
        program: PathBuf::from("osascript"),
        args: vec![
            "-e".to_string(),
            "tell application \"Terminal\" to activate".to_string(),
            "-e".to_string(),
            script,
        ],
    }
}

/// Constructs the Linux terminal emulator command for a specific terminal binary.
#[must_use]
pub fn build_linux_terminal_command(
    terminal_name: &str,
    terminal_path: &Path,
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
) -> LaunchCommandSpec {
    let separator = match terminal_name {
        "gnome-terminal" | "kitty" => "--",
        _ => "-e",
    };
    LaunchCommandSpec {
        program: terminal_path.to_path_buf(),
        args: vec![
            separator.to_string(),
            bin.to_string_lossy().into_owned(),
            "--bridge-url".to_string(),
            bridge_url.to_string(),
            "--session".to_string(),
            session_id.to_string(),
        ],
    }
}

/// Probes [`LINUX_TERMINAL_CANDIDATES`] in order using `probe` and returns the first command.
#[must_use]
pub fn resolve_linux_terminal_command<F>(
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
    mut probe: F,
) -> Option<LaunchCommandSpec>
where
    F: FnMut(&str) -> Option<PathBuf>,
{
    for name in LINUX_TERMINAL_CANDIDATES {
        if let Some(term_path) = probe(name) {
            return Some(build_linux_terminal_command(
                name, &term_path, bin, bridge_url, session_id,
            ));
        }
    }
    None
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
        if is_executable_file(&sibling) {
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

        if !is_executable_file(&bin) && find_in_path(&bin.to_string_lossy()).is_none() {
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
    let wt = find_in_path("wt.exe");
    let cmd = build_windows_terminal_command(wt.as_deref(), bin, bridge_url, session_id);
    Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            DesktopError::Launcher(format!(
                "failed to spawn terminal ({}): {err}",
                cmd.program.display()
            ))
        })?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn spawn_terminal_for_tui(
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
) -> Result<(), DesktopError> {
    let cmd = build_macos_terminal_command(bin, bridge_url, session_id);
    let child = Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| DesktopError::Launcher(format!("failed to spawn Terminal.app: {err}")))?;
    reap_child_detached(child);
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_terminal_for_tui(
    bin: &Path,
    bridge_url: &str,
    session_id: &str,
) -> Result<(), DesktopError> {
    if let Some(cmd) = resolve_linux_terminal_command(bin, bridge_url, session_id, find_in_path) {
        let child = Command::new(&cmd.program)
            .args(&cmd.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                DesktopError::Launcher(format!(
                    "failed to spawn terminal ({}): {err}",
                    cmd.program.display()
                ))
            })?;
        reap_child_detached(child);
        return Ok(());
    }

    // Fallback for headless environments without a graphical terminal emulator.
    let child = Command::new(bin)
        .args(["--bridge-url", bridge_url, "--session", session_id])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|err| DesktopError::Launcher(format!("failed to spawn soma-tui: {err}")))?;
    reap_child_detached(child);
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
