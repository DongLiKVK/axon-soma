#[cfg(target_os = "windows")]
use std::time::{SystemTime, UNIX_EPOCH};

use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::DesktopError;
use crate::security::WINDOW_EVENT_MAX_BODY_BYTES;

use super::super::{DesktopBody, error_response, json_response, read_body_with_limit};

const MAX_PICK_INITIAL_DIR_LEN: usize = 4096;
pub(super) const MAX_CAPTURE_PNG_BYTES: usize = 16 * 1024 * 1024;
const MAX_NOTIFY_TITLE_CHARS: usize = 120;
const MAX_NOTIFY_BODY_CHARS: usize = 400;
const MAX_NOTIFY_TAG_CHARS: usize = 64;

#[derive(Debug, Default, Deserialize)]
struct PickFolderRequest {
    #[serde(default)]
    initial_dir: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct PickFolderResponse {
    pub(super) ok: bool,
    pub(super) supported: bool,
    pub(super) cancelled: bool,
    pub(super) path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CaptureScreenshotRequest {
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct CaptureScreenshotResponse {
    pub(super) ok: bool,
    pub(super) supported: bool,
    pub(super) cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NotifyRequest {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct NotifyResponse {
    pub(super) ok: bool,
    pub(super) dispatched: bool,
    pub(super) supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

async fn read_json_or_default<T: DeserializeOwned + Default>(
    req: Request<Incoming>,
) -> Result<T, DesktopError> {
    let bytes = read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await?;
    if bytes.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|err| DesktopError::InvalidRequest(format!("invalid JSON body: {err}")))
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(target_os = "windows")]
fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

#[cfg(target_os = "windows")]
fn parse_dims(raw: &str) -> (Option<u32>, Option<u32>) {
    raw.trim().split_once('x').map_or((None, None), |(w, h)| {
        (w.trim().parse().ok(), h.trim().parse().ok())
    })
}

pub(in crate::server) async fn handle_pick_folder(req: Request<Incoming>) -> Response<DesktopBody> {
    let parsed: PickFolderRequest = match read_json_or_default(req).await {
        Ok(val) => val,
        Err(err) => return error_response(err),
    };
    if parsed
        .initial_dir
        .as_deref()
        .is_some_and(|d| d.contains('\0') || d.len() > MAX_PICK_INITIAL_DIR_LEN)
    {
        return error_response(DesktopError::InvalidRequest("invalid initial_dir".into()));
    }
    let initial_dir = parsed
        .initial_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match tokio::task::spawn_blocking(move || pick_folder_blocking(initial_dir)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io("folder picker task failed".into())),
    }
}

#[cfg(target_os = "windows")]
fn pick_folder_blocking(initial_dir: Option<String>) -> PickFolderResponse {
    use std::process::Command;
    let run_shell = |exe: &str| {
        let mut cmd = Command::new(exe);
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            super::win_scripts::WIN_PICK_FOLDER_SCRIPT,
        ]);
        if let Some(dir) = initial_dir.as_deref() {
            cmd.env("SOMA_PICK_INITIAL_DIR", dir);
        } else {
            cmd.env_remove("SOMA_PICK_INITIAL_DIR");
        }
        cmd.output()
    };
    match run_shell("pwsh.exe").or_else(|_| run_shell("powershell.exe")) {
        Ok(out) if out.status.success() => {
            let selected = String::from_utf8_lossy(&out.stdout).trim().to_string();
            PickFolderResponse {
                ok: true,
                supported: true,
                cancelled: selected.is_empty(),
                path: (!selected.is_empty()).then_some(selected),
                error: None,
            }
        }
        Ok(out) => PickFolderResponse {
            supported: true,
            error: Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
            ..Default::default()
        },
        Err(err) => PickFolderResponse {
            error: Some(err.to_string()),
            ..Default::default()
        },
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn pick_folder_blocking(initial_dir: Option<String>) -> PickFolderResponse {
    super::unix_dialogs::pick_folder_unix(initial_dir)
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn pick_folder_blocking(_initial_dir: Option<String>) -> PickFolderResponse {
    PickFolderResponse {
        error: Some("native folder picker unavailable on this platform".into()),
        ..Default::default()
    }
}

pub(in crate::server) async fn handle_capture_screenshot(
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let parsed: CaptureScreenshotRequest = match read_json_or_default(req).await {
        Ok(val) => val,
        Err(err) => return error_response(err),
    };
    let mode = parsed
        .mode
        .as_deref()
        .unwrap_or("region")
        .trim()
        .to_ascii_lowercase();
    if mode != "region" && mode != "fullscreen" {
        return error_response(DesktopError::InvalidRequest(
            "mode must be 'region' or 'fullscreen'".into(),
        ));
    }
    match tokio::task::spawn_blocking(move || capture_screenshot_blocking(&mode)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io("screenshot capture task failed".into())),
    }
}

#[cfg(target_os = "windows")]
fn capture_screenshot_blocking(mode: &str) -> CaptureScreenshotResponse {
    use std::process::Command;
    let ts = now_unix_ms();
    let filename = format!("screenshot-{ts}.png");
    let out_path =
        std::env::temp_dir().join(format!("soma-capture-{}-{ts}.png", std::process::id()));
    let script = if mode == "fullscreen" {
        super::win_scripts::WIN_CAPTURE_FULLSCREEN_SCRIPT
    } else {
        super::win_scripts::WIN_CAPTURE_REGION_SCRIPT
    };
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .env("SOMA_CAPTURE_OUT", &out_path)
        .output();
    let raw_bytes = std::fs::read(&out_path);
    let _ = std::fs::remove_file(&out_path);
    let out = match output {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            return CaptureScreenshotResponse {
                supported: true,
                error: Some(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                ..Default::default()
            };
        }
        Err(err) => {
            return CaptureScreenshotResponse {
                error: Some(err.to_string()),
                ..Default::default()
            };
        }
    };
    let Some(png_bytes) = raw_bytes.ok().filter(|b| !b.is_empty()) else {
        return CaptureScreenshotResponse {
            ok: true,
            supported: true,
            cancelled: true,
            ..Default::default()
        };
    };
    if png_bytes.len() > MAX_CAPTURE_PNG_BYTES {
        return CaptureScreenshotResponse {
            supported: true,
            error: Some("captured screenshot exceeds 16 MiB limit".into()),
            ..Default::default()
        };
    }
    let (width, height) = parse_dims(&String::from_utf8_lossy(&out.stdout));
    CaptureScreenshotResponse {
        ok: true,
        supported: true,
        media_type: Some("image/png".into()),
        filename: Some(filename),
        width,
        height,
        data_base64: Some(axon_protocol::base64_encode(&png_bytes)),
        ..Default::default()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn capture_screenshot_blocking(mode: &str) -> CaptureScreenshotResponse {
    super::unix_dialogs::capture_screenshot_unix(mode)
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn capture_screenshot_blocking(_mode: &str) -> CaptureScreenshotResponse {
    CaptureScreenshotResponse {
        error: Some("native screenshot capture unavailable on this platform".into()),
        ..Default::default()
    }
}

pub(in crate::server) async fn handle_notify(req: Request<Incoming>) -> Response<DesktopBody> {
    let parsed: NotifyRequest =
        match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES)
            .await
            .and_then(|b| {
                serde_json::from_slice(&b).map_err(|err| {
                    DesktopError::InvalidRequest(format!("invalid JSON body: {err}"))
                })
            }) {
            Ok(val) => val,
            Err(err) => return error_response(err),
        };
    let title = sanitize_single_line(&parsed.title, MAX_NOTIFY_TITLE_CHARS);
    if title.is_empty() {
        return error_response(DesktopError::InvalidRequest(
            "notification title must not be empty".into(),
        ));
    }
    let body = sanitize_single_line(&parsed.body, MAX_NOTIFY_BODY_CHARS);
    let tag = parsed
        .tag
        .as_deref()
        .map(|t| sanitize_single_line(t, MAX_NOTIFY_TAG_CHARS))
        .filter(|t| !t.is_empty());
    if parsed.dry_run {
        return json_response(
            StatusCode::OK,
            &NotifyResponse {
                ok: true,
                supported: cfg!(any(
                    target_os = "windows",
                    target_os = "macos",
                    target_os = "linux"
                )),
                tag,
                ..Default::default()
            },
        );
    }
    match tokio::task::spawn_blocking(move || notify_blocking(title, body, tag)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io("notification task failed".into())),
    }
}

#[cfg(target_os = "windows")]
fn notify_blocking(title: String, body: String, tag: Option<String>) -> NotifyResponse {
    use std::process::Command;
    match Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            super::win_scripts::WIN_NOTIFY_SCRIPT,
        ])
        .env("SOMA_TOAST_TITLE", title)
        .env("SOMA_TOAST_BODY", body)
        .output()
    {
        Ok(out) if out.status.success() => NotifyResponse {
            ok: true,
            dispatched: true,
            supported: true,
            tag,
            error: None,
        },
        Ok(out) => NotifyResponse {
            supported: true,
            tag,
            error: Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
            ..Default::default()
        },
        Err(err) => NotifyResponse {
            tag,
            error: Some(err.to_string()),
            ..Default::default()
        },
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn notify_blocking(title: String, body: String, tag: Option<String>) -> NotifyResponse {
    super::unix_dialogs::notify_unix(title, body, tag)
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn notify_blocking(_title: String, _body: String, tag: Option<String>) -> NotifyResponse {
    NotifyResponse {
        tag,
        error: Some("native desktop notification unavailable on this platform".into()),
        ..Default::default()
    }
}
