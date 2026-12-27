#![cfg(all(feature = "chrome-shell", feature = "tui-launcher"))]

use std::path::{Path, PathBuf};

use soma_desktop::{
    AppWindowSpec, DesktopError, LINUX_TERMINAL_CANDIDATES, SYSTEM_BROWSER_SHELL_KIND,
    TargetPlatform, WATCHER_DISCOVERY_TIMEOUT_MS, WATCHER_POLL_FAST_MS,
    WATCHER_POLL_FAST_WINDOW_MS, WATCHER_POLL_IDLE_MS, WATCHER_POLL_WARM_MS,
    WATCHER_POLL_WARM_WINDOW_MS, WINDOWS_APP_USER_MODEL_ID, WINDOWS_ICON_WATCHER_EXE_NAME,
    WindowsWatcherBackend, build_linux_terminal_command, build_macos_terminal_command,
    build_system_browser_command_for, build_windows_terminal_command, escape_applescript_string,
    resolve_launch_plan, resolve_linux_terminal_command, resolve_windows_watcher_backend,
    shell_single_quote, windows_icon_watcher_path, windows_watcher_poll_delay_ms,
};

#[test]
fn system_browser_fallback_builds_expected_platform_commands() {
    let url = "http://127.0.0.1:4780/";

    let win = build_system_browser_command_for(TargetPlatform::Windows, url)
        .expect("windows system browser cmd");
    assert_eq!(win.program, PathBuf::from("cmd.exe"));
    assert_eq!(win.args, vec!["/C", "start", "", url]);

    let mac = build_system_browser_command_for(TargetPlatform::MacOs, url)
        .expect("macos system browser cmd");
    assert_eq!(mac.program, PathBuf::from("open"));
    assert_eq!(mac.args, vec![url]);

    let linux = build_system_browser_command_for(TargetPlatform::Linux, url)
        .expect("linux system browser cmd");
    assert_eq!(linux.program, PathBuf::from("xdg-open"));
    assert_eq!(linux.args, vec![url]);
}

#[test]
fn system_browser_fallback_rejects_non_loopback_and_shell_metacharacters() {
    let remote = build_system_browser_command_for(TargetPlatform::Windows, "http://example.com/");
    assert!(matches!(remote, Err(DesktopError::NonLoopbackForbidden(_))));

    let bad_scheme = build_system_browser_command_for(TargetPlatform::Linux, "file:///etc/passwd");
    assert!(matches!(bad_scheme, Err(DesktopError::InvalidUrl(_))));

    let injection = build_system_browser_command_for(
        TargetPlatform::Windows,
        "http://127.0.0.1:4780/?x=1&calc",
    );
    assert!(matches!(injection, Err(DesktopError::InvalidUrl(_))));

    let percent = build_system_browser_command_for(
        TargetPlatform::Windows,
        "http://127.0.0.1:4780/?x=%COMSPEC%",
    );
    assert!(matches!(percent, Err(DesktopError::InvalidUrl(_))));
}

#[test]
fn resolve_launch_plan_falls_back_to_system_browser_shell_kind() {
    let spec = AppWindowSpec {
        url: "http://127.0.0.1:4780/".to_string(),
        profile_dir: PathBuf::from("C:/tmp/axon-profile"),
        width: 1440,
        height: 920,
    };

    let (fallback_kind, fallback_cmd) =
        resolve_launch_plan(&spec, None, TargetPlatform::Linux).expect("fallback plan");
    assert_eq!(fallback_kind, SYSTEM_BROWSER_SHELL_KIND);
    assert_eq!(fallback_kind, "system-browser");
    assert_eq!(fallback_cmd.program, PathBuf::from("xdg-open"));
    assert_eq!(fallback_cmd.args, vec!["http://127.0.0.1:4780/"]);

    let (app_kind, app_cmd) = resolve_launch_plan(
        &spec,
        Some((
            "edge-app".to_string(),
            PathBuf::from("/usr/bin/microsoft-edge"),
        )),
        TargetPlatform::Linux,
    )
    .expect("app plan");
    assert_eq!(app_kind, "edge-app");
    assert_eq!(app_cmd.program, PathBuf::from("/usr/bin/microsoft-edge"));
    assert!(
        app_cmd
            .args
            .contains(&"--app=http://127.0.0.1:4780/".to_string())
    );
}

#[test]
fn macos_tui_terminal_command_escapes_spaces_and_quotes() {
    assert_eq!(shell_single_quote("/tmp/a'b c"), "'/tmp/a'\\''b c'");
    assert_eq!(escape_applescript_string("a\"b\\c\nd"), "a\\\"b\\\\c d");

    let cmd = build_macos_terminal_command(
        Path::new("/Applications/Axon Soma/soma'tui"),
        "http://127.0.0.1:4780",
        "sess_1",
    );
    assert_eq!(cmd.program, PathBuf::from("osascript"));
    assert_eq!(cmd.args.len(), 4);
    assert_eq!(cmd.args[0], "-e");
    assert_eq!(cmd.args[1], "tell application \"Terminal\" to activate");
    assert_eq!(cmd.args[2], "-e");
    assert!(cmd.args[3].starts_with("tell application \"Terminal\" to do script \""));
    // `escape_applescript_string` doubles the backslash from POSIX single-quote escaping.
    assert!(cmd.args[3].contains(r"soma'\\''tui"));
    assert!(cmd.args[3].contains("--bridge-url 'http://127.0.0.1:4780'"));
    assert!(cmd.args[3].contains("--session 'sess_1'"));
}

#[test]
fn linux_tui_terminal_probe_respects_order_and_flags() {
    assert_eq!(
        LINUX_TERMINAL_CANDIDATES,
        &[
            "x-terminal-emulator",
            "gnome-terminal",
            "konsole",
            "alacritty",
            "kitty",
        ]
    );

    let bin = Path::new("/usr/local/bin/soma-tui");
    let url = "http://127.0.0.1:4780";

    let mut seen = Vec::new();
    let picked = resolve_linux_terminal_command(bin, url, "s1", |name| {
        seen.push(name.to_string());
        (name == "konsole" || name == "kitty").then(|| PathBuf::from(format!("/usr/bin/{name}")))
    })
    .expect("should pick konsole before kitty");
    assert_eq!(
        seen,
        vec!["x-terminal-emulator", "gnome-terminal", "konsole"]
    );
    assert_eq!(picked.program, PathBuf::from("/usr/bin/konsole"));
    assert_eq!(
        picked.args,
        vec![
            "-e",
            "/usr/local/bin/soma-tui",
            "--bridge-url",
            url,
            "--session",
            "s1",
        ]
    );

    let gnome = build_linux_terminal_command(
        "gnome-terminal",
        Path::new("/usr/bin/gnome-terminal"),
        bin,
        url,
        "s2",
    );
    assert_eq!(gnome.args[0], "--");

    let kitty = build_linux_terminal_command("kitty", Path::new("/usr/bin/kitty"), bin, url, "s3");
    assert_eq!(kitty.args[0], "--");

    let alacritty =
        build_linux_terminal_command("alacritty", Path::new("/usr/bin/alacritty"), bin, url, "s4");
    assert_eq!(alacritty.args[0], "-e");

    let none = resolve_linux_terminal_command(bin, url, "s5", |_| None);
    assert!(none.is_none());
}

#[test]
fn windows_tui_terminal_command_uses_wt_or_cmd_start() {
    let bin = Path::new(r"C:\soma\soma-tui.exe");
    let url = "http://127.0.0.1:4780";

    let wt =
        build_windows_terminal_command(Some(Path::new(r"C:\WindowsApps\wt.exe")), bin, url, "s1");
    assert_eq!(wt.program, PathBuf::from(r"C:\WindowsApps\wt.exe"));
    assert_eq!(
        wt.args[0..5],
        ["-w", "new", "--title", "Axon Soma TUI", "--"]
    );

    let cmd = build_windows_terminal_command(None, bin, url, "s1");
    assert_eq!(cmd.program, PathBuf::from("cmd.exe"));
    assert_eq!(cmd.args[0..3], ["/C", "start", "Axon Soma TUI"]);
}

#[test]
fn windows_icon_watcher_constants_path_backoff_and_degradation() {
    let profile = Path::new("C:/tmp/profile");
    assert_eq!(WINDOWS_APP_USER_MODEL_ID, "Axon.Soma.Desktop");
    assert_eq!(
        windows_icon_watcher_path(profile),
        profile.join(WINDOWS_ICON_WATCHER_EXE_NAME)
    );
    assert!(WINDOWS_ICON_WATCHER_EXE_NAME.ends_with(".exe"));

    // Backoff constants avoid aggressive 8ms busy-looping and escalate monotonically.
    const {
        assert!(WATCHER_POLL_FAST_MS >= 16);
        assert!(WATCHER_POLL_FAST_WINDOW_MS <= 1_000);
        assert!(WATCHER_POLL_FAST_MS < WATCHER_POLL_WARM_MS);
        assert!(WATCHER_POLL_WARM_MS < WATCHER_POLL_IDLE_MS);
        assert!(WATCHER_POLL_WARM_WINDOW_MS < WATCHER_DISCOVERY_TIMEOUT_MS);
    }

    assert_eq!(
        windows_watcher_poll_delay_ms(0, false),
        WATCHER_POLL_FAST_MS
    );
    assert_eq!(
        windows_watcher_poll_delay_ms(WATCHER_POLL_FAST_WINDOW_MS - 1, false),
        WATCHER_POLL_FAST_MS
    );
    assert_eq!(
        windows_watcher_poll_delay_ms(WATCHER_POLL_FAST_WINDOW_MS, false),
        WATCHER_POLL_WARM_MS
    );
    assert_eq!(
        windows_watcher_poll_delay_ms(100, true),
        WATCHER_POLL_WARM_MS
    );
    assert_eq!(
        windows_watcher_poll_delay_ms(WATCHER_POLL_WARM_WINDOW_MS, true),
        WATCHER_POLL_IDLE_MS
    );
    assert_eq!(
        windows_watcher_poll_delay_ms(WATCHER_POLL_WARM_WINDOW_MS, false),
        WATCHER_POLL_IDLE_MS
    );

    assert_eq!(
        resolve_windows_watcher_backend(true, true),
        WindowsWatcherBackend::CompiledCSharp
    );
    assert_eq!(
        resolve_windows_watcher_backend(false, true),
        WindowsWatcherBackend::PowerShellFallback
    );
    assert_eq!(
        resolve_windows_watcher_backend(false, false),
        WindowsWatcherBackend::Disabled
    );
}
