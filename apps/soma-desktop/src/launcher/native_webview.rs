//! Native Rust WebView2 / WKWebView desktop shell built on `tao` + `wry`.

use std::path::Path;
#[cfg(any(windows, target_os = "macos"))]
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Icon, Theme as TaoTheme, WindowBuilder};
use url::Url;
use wry::{NewWindowResponse, Theme as WryTheme, WebContext, WebView, WebViewBuilder};

#[cfg(windows)]
use tao::platform::windows::{EventLoopBuilderExtWindows, IconExtWindows, WindowBuilderExtWindows};
#[cfg(windows)]
use wry::WebViewBuilderExtWindows;

use super::AppWindowSpec;
use crate::{DesktopError, parse_loopback_http_url};

/// Shell identifier reported when the native `tao` + `wry` WebView window is active.
pub const NATIVE_WEBVIEW_SHELL_KIND: &str = "native-webview";

const WINDOW_STATE_FILE: &str = "window-state.json";
const UI_PREFS_FILE: &str = "desktop-ui-prefs.json";
const WEBVIEW_DATA_DIR: &str = "webview2-data";
const WINDOW_TITLE: &str = "Soma";
const MAX_IPC_COMMAND_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowThemeHint {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeWindowEvent {
    Drag,
    Minimize,
    ToggleMaximize,
    Close,
    SetTheme(WindowThemeHint),
}

fn env_flag_native_frame() -> bool {
    matches!(
        std::env::var("SOMA_NATIVE_FRAME")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

#[must_use]
const fn should_use_custom_titlebar(is_windows: bool, force_native_frame: bool) -> bool {
    is_windows && !force_native_frame
}

fn should_accept_ipc_origin(base_url: &Url, request_uri: &str) -> bool {
    let Ok(parsed) = Url::parse(request_uri) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.origin() == base_url.origin()
}

fn parse_window_ipc_command(raw: &str) -> Option<NativeWindowEvent> {
    if raw.len() > MAX_IPC_COMMAND_BYTES {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let msg_type = val.get("type")?.as_str()?;
    match msg_type {
        "window_control" => match val.get("action")?.as_str()? {
            "drag" => Some(NativeWindowEvent::Drag),
            "minimize" => Some(NativeWindowEvent::Minimize),
            "toggle_maximize" => Some(NativeWindowEvent::ToggleMaximize),
            "close" => Some(NativeWindowEvent::Close),
            _ => None,
        },
        "window_theme" => match val.get("theme")?.as_str()? {
            "light" => Some(NativeWindowEvent::SetTheme(WindowThemeHint::Light)),
            "dark" => Some(NativeWindowEvent::SetTheme(WindowThemeHint::Dark)),
            _ => None,
        },
        _ => None,
    }
}

fn sync_maximized_state(webview: Option<&WebView>, maximized: bool) {
    let Some(wv) = webview else {
        return;
    };
    let flag = if maximized { "true" } else { "false" };
    let script = format!(
        "document.documentElement.dataset.windowMaximized='{flag}';window.dispatchEvent(new CustomEvent('soma:window-state',{{detail:{{maximized:{flag}}}}}));"
    );
    let _ = wv.evaluate_script(&script);
}

const MIN_WIDTH: u32 = 848;
const MAX_WIDTH: u32 = 3840;
const MIN_HEIGHT: u32 = 600;
const MAX_HEIGHT: u32 = 2160;
const DEFAULT_WIDTH: u32 = 1440;
const DEFAULT_HEIGHT: u32 = 920;
const MIN_VALID_COORD: i32 = -10_000;

const LIGHT_BG: (u8, u8, u8, u8) = (245, 244, 240, 255);
const DARK_BG: (u8, u8, u8, u8) = (16, 16, 19, 255);

#[cfg(windows)]
const WEBVIEW2_BROWSER_ARGS: &str = "--disable-features=PasswordManagerOnboarding,PasswordLeakDetection,AutofillServerCommunication,msEdgePasswordManager,msEdgeWallet";

/// Persisted geometry and maximized state for the native desktop window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default)]
    pub maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            x: None,
            y: None,
            maximized: false,
        }
    }
}

impl WindowState {
    /// Clamps dimensions to supported bounds and drops bogus minimized coordinates.
    #[must_use]
    pub fn clamped(mut self) -> Self {
        self.width = self.width.clamp(MIN_WIDTH, MAX_WIDTH);
        self.height = self.height.clamp(MIN_HEIGHT, MAX_HEIGHT);
        if self.x.is_some_and(|x| x <= MIN_VALID_COORD)
            || self.y.is_some_and(|y| y <= MIN_VALID_COORD)
        {
            self.x = None;
            self.y = None;
        }
        self
    }
}

/// Reports whether the platform WebView runtime (WebView2 on Windows, WKWebView on macOS)
/// is available for creating a native window.
#[must_use]
pub fn is_native_webview_available() -> bool {
    wry::webview_version().is_ok()
}

fn load_window_state(data_dir: &Path) -> WindowState {
    let path = data_dir.join(WINDOW_STATE_FILE);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<WindowState>(&raw).ok())
        .map(WindowState::clamped)
        .unwrap_or_default()
}

fn save_window_state(data_dir: &Path, state: &WindowState) {
    let clamped = state.clone().clamped();
    let Ok(bytes) = serde_json::to_vec_pretty(&clamped) else {
        return;
    };
    if std::fs::create_dir_all(data_dir).is_err() {
        return;
    }
    let path = data_dir.join(WINDOW_STATE_FILE);
    let tmp = data_dir.join(format!("{WINDOW_STATE_FILE}.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::write(&path, &bytes);
    }
}

fn resolve_theme_from_scheme(scheme: Option<&str>) -> ((u8, u8, u8, u8), TaoTheme, WryTheme) {
    match scheme.map(str::trim) {
        Some("light") => (LIGHT_BG, TaoTheme::Light, WryTheme::Light),
        _ => (DARK_BG, TaoTheme::Dark, WryTheme::Dark),
    }
}

fn read_ui_color_scheme(data_dir: &Path) -> Option<String> {
    let path = data_dir.join(UI_PREFS_FILE);
    let raw = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("color_scheme")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

#[cfg(windows)]
fn load_window_icon(webview_data_dir: &Path) -> Option<Icon> {
    let ico_path = super::write_app_icon_file(webview_data_dir).ok()?;
    Icon::from_path(&ico_path, None).ok()
}

#[cfg(not(windows))]
fn load_window_icon(_webview_data_dir: &Path) -> Option<Icon> {
    None
}

fn should_open_externally(base_url: &Url, target: &str) -> bool {
    let Ok(parsed) = Url::parse(target) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    parsed.origin() != base_url.origin()
}

fn validate_external_url(raw_url: &str) -> Option<String> {
    if raw_url.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let normalized = parsed.as_str();
    if normalized.chars().any(char::is_control) {
        return None;
    }
    Some(normalized.to_string())
}

fn open_external_url(raw_url: &str) {
    let Some(normalized) = validate_external_url(raw_url) else {
        return;
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", normalized.as_str()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(mut child) = Command::new("open")
            .arg(normalized.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = normalized;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_native_window_and_webview(
    event_loop: &tao::event_loop::EventLoop<NativeWindowEvent>,
    web_context: &mut WebContext,
    url: &str,
    base_url: Url,
    state: &WindowState,
    scheme: Option<&str>,
    icon: Option<Icon>,
    custom_titlebar: bool,
    devtools: bool,
) -> Result<(tao::window::Window, WebView), DesktopError> {
    let (bg_rgba, tao_theme, wry_theme) = resolve_theme_from_scheme(scheme);
    let proxy = event_loop.create_proxy();

    let mut win_builder = WindowBuilder::new()
        .with_title(WINDOW_TITLE)
        .with_inner_size(LogicalSize::new(
            f64::from(state.width),
            f64::from(state.height),
        ))
        .with_min_inner_size(LogicalSize::new(
            f64::from(MIN_WIDTH),
            f64::from(MIN_HEIGHT),
        ))
        .with_maximized(state.maximized)
        .with_theme(Some(tao_theme))
        .with_window_icon(icon.clone());

    if let (Some(x), Some(y)) = (state.x, state.y) {
        win_builder = win_builder.with_position(PhysicalPosition::new(x, y));
    }

    #[cfg(windows)]
    {
        win_builder = win_builder.with_taskbar_icon(icon);
        if custom_titlebar {
            win_builder = win_builder
                .with_decorations(false)
                .with_undecorated_shadow(true);
        }
    }

    let window = win_builder
        .build(event_loop)
        .map_err(|err| DesktopError::Launcher(format!("failed to create native window: {err}")))?;

    let ipc_base_url = base_url.clone();
    let mut wv_builder = WebViewBuilder::new_with_web_context(web_context)
        .with_url(url)
        .with_clipboard(true)
        .with_background_color(bg_rgba)
        .with_devtools(devtools)
        .with_ipc_handler(move |req| {
            if !should_accept_ipc_origin(&ipc_base_url, &req.uri().to_string()) {
                return;
            }
            if let Some(ev) = parse_window_ipc_command(req.body()) {
                let _ = proxy.send_event(ev);
            }
        })
        .with_new_window_req_handler(move |target_url, _features| {
            if should_open_externally(&base_url, &target_url) {
                open_external_url(&target_url);
            }
            NewWindowResponse::Deny
        });

    if custom_titlebar {
        let init_js = format!(
            "window.__SOMA_NATIVE_WINDOW__={{customTitlebar:true,maximized:{}}};",
            if state.maximized { "true" } else { "false" }
        );
        wv_builder = wv_builder.with_initialization_script_for_main_only(init_js, true);
    }

    #[cfg(windows)]
    {
        wv_builder = wv_builder
            .with_browser_extensions_enabled(false)
            .with_additional_browser_args(WEBVIEW2_BROWSER_ARGS)
            .with_theme(wry_theme);
    }
    #[cfg(not(windows))]
    let _ = wry_theme;

    let webview = wv_builder.build(&window).map_err(|err| {
        DesktopError::Launcher(format!("failed to initialize native webview: {err}"))
    })?;
    Ok((window, webview))
}

#[allow(clippy::too_many_arguments)]
fn handle_native_loop_event(
    event: Event<'_, NativeWindowEvent>,
    control_flow: &mut ControlFlow,
    window: &tao::window::Window,
    webview: &mut Option<WebView>,
    state: &mut WindowState,
    last_maximized: &mut bool,
    custom_titlebar: bool,
    data_dir: &Path,
    on_close: &mut Option<Box<dyn FnOnce()>>,
) {
    *control_flow = ControlFlow::Wait;
    match event {
        Event::WindowEvent {
            event: WindowEvent::Resized(size),
            ..
        } => {
            let maximized = window.is_maximized();
            state.maximized = maximized;
            if maximized != *last_maximized {
                *last_maximized = maximized;
                if custom_titlebar {
                    sync_maximized_state(webview.as_ref(), maximized);
                }
            }
            if !maximized && !window.is_minimized() {
                let logical = size.to_logical::<f64>(window.scale_factor());
                state.width = (logical.width.round() as u32).clamp(MIN_WIDTH, MAX_WIDTH);
                state.height = (logical.height.round() as u32).clamp(MIN_HEIGHT, MAX_HEIGHT);
            }
        }
        Event::WindowEvent {
            event: WindowEvent::Moved(pos),
            ..
        } => {
            if !window.is_maximized()
                && !window.is_minimized()
                && pos.x > MIN_VALID_COORD
                && pos.y > MIN_VALID_COORD
            {
                state.x = Some(pos.x);
                state.y = Some(pos.y);
            }
        }
        Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } => {
            state.maximized = window.is_maximized();
            save_window_state(data_dir, state);
            if let Some(cb) = on_close.take() {
                cb();
            }
            let _ = webview.take();
            *control_flow = ControlFlow::Exit;
        }
        Event::UserEvent(ev) => match ev {
            NativeWindowEvent::Drag => {
                let _ = window.drag_window();
            }
            NativeWindowEvent::Minimize => {
                window.set_minimized(true);
            }
            NativeWindowEvent::ToggleMaximize => {
                let next = !window.is_maximized();
                window.set_maximized(next);
                *last_maximized = next;
                if custom_titlebar {
                    sync_maximized_state(webview.as_ref(), next);
                }
            }
            NativeWindowEvent::Close => {
                state.maximized = window.is_maximized();
                save_window_state(data_dir, state);
                if let Some(cb) = on_close.take() {
                    cb();
                }
                let _ = webview.take();
                *control_flow = ControlFlow::Exit;
            }
            NativeWindowEvent::SetTheme(hint) => {
                let theme = match hint {
                    WindowThemeHint::Light => TaoTheme::Light,
                    WindowThemeHint::Dark => TaoTheme::Dark,
                };
                window.set_theme(Some(theme));
            }
        },
        _ => {}
    }
}

/// Runs the native `tao` + `wry` desktop window on the calling (main) thread until closed.
///
/// Saves geometry to `<data_dir>/window-state.json`, matches initial background color to
/// `<data_dir>/desktop-ui-prefs.json`, isolates WebView data under `<data_dir>/webview2-data`,
/// redirects cross-origin `http(s)` popups to the OS browser, and invokes `on_close` once on exit.
pub fn run_native_webview_window(
    spec: &AppWindowSpec,
    data_dir: &Path,
    on_close: Box<dyn FnOnce()>,
) -> Result<(), DesktopError> {
    let base_url = parse_loopback_http_url(&spec.url)?;
    if !is_native_webview_available() {
        return Err(DesktopError::Launcher(
            "native WebView runtime is not available".to_string(),
        ));
    }

    let webview_data_dir = data_dir.join(WEBVIEW_DATA_DIR);
    std::fs::create_dir_all(&webview_data_dir).map_err(|err| DesktopError::Io(err.to_string()))?;

    let mut state = load_window_state(data_dir);
    let scheme = read_ui_color_scheme(data_dir);
    let (_, tao_theme, _) = resolve_theme_from_scheme(scheme.as_deref());
    let icon = load_window_icon(&webview_data_dir);
    let devtools = cfg!(debug_assertions) || std::env::var("SOMA_DEVTOOLS").is_ok_and(|v| v == "1");

    let mut el_builder = EventLoopBuilder::<NativeWindowEvent>::with_user_event();
    #[cfg(windows)]
    {
        el_builder.with_theme(Some(tao_theme));
    }
    let mut event_loop = el_builder.build();
    let custom_titlebar = should_use_custom_titlebar(cfg!(windows), env_flag_native_frame());
    let mut web_context = WebContext::new(Some(webview_data_dir));
    let (window, built_webview) = build_native_window_and_webview(
        &event_loop,
        &mut web_context,
        &spec.url,
        base_url,
        &state,
        scheme.as_deref(),
        icon,
        custom_titlebar,
        devtools,
    )?;
    let mut webview = Some(built_webview);
    let mut last_maximized = window.is_maximized();
    let mut on_close = Some(on_close);
    let data_dir_owned = data_dir.to_path_buf();

    event_loop.run_return(move |event, _, control_flow| {
        handle_native_loop_event(
            event,
            control_flow,
            &window,
            &mut webview,
            &mut state,
            &mut last_maximized,
            custom_titlebar,
            &data_dir_owned,
            &mut on_close,
        );
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_state_roundtrip_and_clamping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = WindowState {
            width: 500,
            height: 9999,
            x: Some(-32000),
            y: Some(120),
            maximized: true,
        };
        save_window_state(dir.path(), &raw);
        let loaded = load_window_state(dir.path());
        assert_eq!(loaded.width, MIN_WIDTH);
        assert_eq!(loaded.height, MAX_HEIGHT);
        assert_eq!(loaded.x, None);
        assert_eq!(loaded.y, None);
        assert!(loaded.maximized);

        let valid = WindowState {
            width: 1280,
            height: 800,
            x: Some(40),
            y: Some(60),
            maximized: false,
        };
        save_window_state(dir.path(), &valid);
        assert_eq!(load_window_state(dir.path()), valid);
    }

    #[test]
    fn theme_mapping_matches_ui_prefs() {
        let (light_bg, light_tao, light_wry) = resolve_theme_from_scheme(Some("light"));
        assert_eq!(light_bg, LIGHT_BG);
        assert_eq!(light_tao, TaoTheme::Light);
        assert!(matches!(light_wry, WryTheme::Light));

        let (dark_bg, dark_tao, dark_wry) = resolve_theme_from_scheme(Some("dark"));
        assert_eq!(dark_bg, DARK_BG);
        assert_eq!(dark_tao, TaoTheme::Dark);
        assert!(matches!(dark_wry, WryTheme::Dark));

        let (def_bg, def_tao, def_wry) = resolve_theme_from_scheme(None);
        assert_eq!(def_bg, DARK_BG);
        assert_eq!(def_tao, TaoTheme::Dark);
        assert!(matches!(def_wry, WryTheme::Dark));
    }

    #[test]
    fn external_url_validation_allows_query_and_percent_encoding() {
        assert_eq!(
            validate_external_url("https://example.com/search?a=1&b=2&lang=zh").as_deref(),
            Some("https://example.com/search?a=1&b=2&lang=zh")
        );
        assert_eq!(
            validate_external_url("https://example.com/docs/%E4%B8%AD%E6%96%87?q=hello%20world")
                .as_deref(),
            Some("https://example.com/docs/%E4%B8%AD%E6%96%87?q=hello%20world")
        );
        assert_eq!(
            validate_external_url("http://127.0.0.1:9999/a;b=1?x=1&y=2%203").as_deref(),
            Some("http://127.0.0.1:9999/a;b=1?x=1&y=2%203")
        );
        assert_eq!(validate_external_url("https://example.com/\r\nbad"), None);
        assert_eq!(validate_external_url("https://example.com/\0bad"), None);
        assert_eq!(validate_external_url("https://example.com/ok\n"), None);
        assert_eq!(validate_external_url("https://example.com/a\tb"), None);
        assert_eq!(validate_external_url("javascript:alert(1)"), None);
        assert_eq!(validate_external_url("file:///C:/Windows/win.ini"), None);
        assert_eq!(validate_external_url("   "), None);
    }

    #[test]
    fn external_url_detection_checks_origin_and_scheme() {
        let base = Url::parse("http://127.0.0.1:4780").expect("base");
        assert!(!should_open_externally(
            &base,
            "http://127.0.0.1:4780/index.html"
        ));
        assert!(should_open_externally(&base, "https://example.com/docs"));
        assert!(should_open_externally(&base, "http://127.0.0.1:9999/other"));
        assert!(!should_open_externally(&base, "javascript:alert(1)"));
    }

    #[test]
    fn custom_titlebar_selection_respects_platform_and_fallback() {
        assert!(should_use_custom_titlebar(true, false));
        assert!(!should_use_custom_titlebar(true, true));
        assert!(!should_use_custom_titlebar(false, false));
        assert!(!should_use_custom_titlebar(false, true));
    }

    #[test]
    fn ipc_origin_check_allows_only_same_origin_http() {
        let base = Url::parse("http://127.0.0.1:4780").expect("base");
        assert!(should_accept_ipc_origin(&base, "http://127.0.0.1:4780/"));
        assert!(should_accept_ipc_origin(
            &base,
            "http://127.0.0.1:4780/index.html?x=1"
        ));
        assert!(!should_accept_ipc_origin(&base, "http://127.0.0.1:4781/"));
        assert!(!should_accept_ipc_origin(&base, "https://example.com/"));
        assert!(!should_accept_ipc_origin(&base, "about:blank"));
        assert!(!should_accept_ipc_origin(&base, "not-a-url"));
    }

    #[test]
    fn parse_window_ipc_command_validates_actions_themes_and_bounds() {
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_control","action":"drag"}"#),
            Some(NativeWindowEvent::Drag)
        );
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_control","action":"minimize"}"#),
            Some(NativeWindowEvent::Minimize)
        );
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_control","action":"toggle_maximize"}"#),
            Some(NativeWindowEvent::ToggleMaximize)
        );
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_control","action":"close"}"#),
            Some(NativeWindowEvent::Close)
        );
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_theme","theme":"light"}"#),
            Some(NativeWindowEvent::SetTheme(WindowThemeHint::Light))
        );
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_theme","theme":"dark"}"#),
            Some(NativeWindowEvent::SetTheme(WindowThemeHint::Dark))
        );
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_control","action":"destroy_all"}"#),
            None
        );
        assert_eq!(
            parse_window_ipc_command(r#"{"type":"window_theme","theme":"neon"}"#),
            None
        );
        assert_eq!(parse_window_ipc_command("not-json"), None);
        let oversized = format!(
            r#"{{"type":"window_control","action":"drag","pad":"{}"}}"#,
            "a".repeat(MAX_IPC_COMMAND_BYTES)
        );
        assert_eq!(parse_window_ipc_command(&oversized), None);
    }
}
