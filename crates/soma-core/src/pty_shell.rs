//! Platform shell command construction and process-tree termination for persistent terminals.

use std::path::Path;
#[cfg(windows)]
use std::process::Stdio;
use std::process::{Child, Command};

#[cfg(windows)]
pub(super) fn build_shell_command(workspace_root: &Path) -> Command {
    use crate::sandbox::{WindowsShellBackend, detect_windows_shell};

    let mut cmd = match detect_windows_shell() {
        WindowsShellBackend::Niubash { niu_exe } => {
            let mut c = Command::new(niu_exe);
            c.args(["--noprofile", "--norc", "-s"]);
            c
        }
        WindowsShellBackend::GitBash { bash_exe, usr_bin } => {
            let mut c = Command::new(bash_exe);
            c.args(["--noprofile", "--norc", "-s"]);
            if let Some(dir) = usr_bin {
                let mut paths = vec![dir];
                if let Some(existing) = std::env::var_os("PATH") {
                    paths.extend(std::env::split_paths(&existing));
                }
                if let Ok(joined) = std::env::join_paths(paths) {
                    c.env("PATH", joined);
                }
            }
            c
        }
        WindowsShellBackend::CmdExe => {
            let mut c = Command::new("cmd");
            c.args(["/Q"]);
            c
        }
    };
    cmd.current_dir(workspace_root);
    cmd
}

#[cfg(not(windows))]
pub(super) fn build_shell_command(workspace_root: &Path) -> Command {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
        .unwrap_or_else(|| "/bin/sh".to_string());
    let mut cmd = Command::new(shell);
    cmd.current_dir(workspace_root);
    cmd
}

#[cfg(windows)]
pub(super) fn terminate_shell_child(child: &mut Child) {
    let pid = child.id().to_string();
    let _ = Command::new("taskkill")
        .args(["/PID", &pid, "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
}

#[cfg(not(windows))]
pub(super) fn terminate_shell_child(child: &mut Child) {
    let _ = child.kill();
}
