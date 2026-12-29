//! Native Rust WebView2 / WKWebView desktop shell built on `tao` + `wry`.

use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Icon, Theme as TaoTheme, WindowBuilder};
use url::Url;
use wry::{NewWindowResponse, Theme as WryTheme, WebContext, WebViewBuilder};

#[cfg(windows)]
use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
#[cfg(windows)]
use wry::WebViewBuilderExtWindows;

use super::AppWindowSpec;
use crate::{DesktopError, parse_loopback_http_url};

/// Shell identifier reported when the native `tao` + `wry` WebView window is active.
pub const NATIVE_WEBVIEW_SHELL_KIND: &str = "native-webview";

const WINDOW_STATE_FILE: &str = "window-state.json";
const UI_PREFS_FILE: &str = "desktop-ui-prefs.json";
const WEBVIEW_DATA_DIR: &str = "webview2-data";
const WINDOW_TITLE: &str = "Axon Soma";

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

fn open_external_url(raw_url: &str) {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return;
    }
    let normalized = parsed.as_str();
    const FORBIDDEN: &[char] = &['&', '|', '<', '>', '^', '%', '"', ';', '`', '\r', '\n'];
    if normalized.chars().any(|ch| FORBIDDEN.contains(&ch)) {
        return;
    }
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut c = Command::new("rundll32.exe");
        c.args(["url.dll,FileProtocolHandler", normalized])
            .creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(normalized);
        c
    };
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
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
    let (bg_rgba, tao_theme, wry_theme) = resolve_theme_from_scheme(scheme.as_deref());
    let icon = load_window_icon(&webview_data_dir);
    let devtools = cfg!(debug_assertions) || std::env::var("SOMA_DEVTOOLS").is_ok_and(|v| v == "1");

    let mut event_loop = EventLoop::new();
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
    }

    let window = win_builder
        .build(&event_loop)
        .map_err(|err| DesktopError::Launcher(format!("failed to create native window: {err}")))?;

    let mut web_context = WebContext::new(Some(webview_data_dir));
    let mut wv_builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(&spec.url)
        .with_clipboard(true)
        .with_background_color(bg_rgba)
        .with_devtools(devtools)
        .with_new_window_req_handler(move |url, _features| {
            if should_open_externally(&base_url, &url) {
                open_external_url(&url);
            }
            NewWindowResponse::Deny
        });

    #[cfg(windows)]
    {
        wv_builder = wv_builder
            .with_browser_extensions_enabled(false)
            .with_additional_browser_args(WEBVIEW2_BROWSER_ARGS)
            .with_theme(wry_theme);
    }
    #[cfg(not(windows))]
    let _ = wry_theme;

    let mut webview = Some(wv_builder.build(&window).map_err(|err| {
        DesktopError::Launcher(format!("failed to initialize native webview: {err}"))
    })?);

    let mut on_close = Some(on_close);
    let data_dir_owned = data_dir.to_path_buf();

    event_loop.run_return(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::Resized(size),
                ..
            } => {
                let maximized = window.is_maximized();
                state.maximized = maximized;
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
                save_window_state(&data_dir_owned, &state);
                if let Some(cb) = on_close.take() {
                    cb();
                }
                let _ = webview.take();
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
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
}
