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
#[cfg(any(target_os = "macos", target_os = "linux"))]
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

#[cfg(any(target_os = "windows", test))]
fn detect_capture_image_format(bytes: &[u8]) -> (&'static str, &'static str) {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ("image/jpeg", "jpg")
    } else {
        ("image/png", "png")
    }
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

#[cfg(any(target_os = "windows", test))]
fn normalize_windows_dialog_dir(raw: &str) -> String {
    let replaced = raw.trim().replace('/', r"\");
    if let Some((prefix, rest)) = replaced.split_at_checked(8)
        && prefix.eq_ignore_ascii_case(r"\\?\UNC\")
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = replaced.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        replaced
    }
}

#[cfg(any(target_os = "windows", test))]
fn strip_ansi_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for seq_ch in chars.by_ref() {
                        if ('@'..='~').contains(&seq_ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(seq_ch) = chars.next() {
                        if seq_ch == '\x07' {
                            break;
                        }
                        if seq_ch == '\x1b' && matches!(chars.peek(), Some('\\')) {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

#[cfg(target_os = "windows")]
fn pick_folder_blocking(initial_dir: Option<String>) -> PickFolderResponse {
    use super::win_capture_cs::CREATE_NO_WINDOW;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    let normalized_dir = initial_dir
        .as_deref()
        .map(normalize_windows_dialog_dir)
        .filter(|s| !s.is_empty());
    let run_shell = |exe: &str| {
        let mut cmd = Command::new(exe);
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            super::win_scripts::WIN_PICK_FOLDER_SCRIPT,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .env("NO_COLOR", "1");
        if let Some(dir) = normalized_dir.as_deref() {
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
            error: Some(strip_ansi_escapes(&String::from_utf8_lossy(&out.stderr))),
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
    use super::win_capture_cs::CREATE_NO_WINDOW;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    static CAPTURE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let ts = now_unix_ms();
    let seq = CAPTURE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out_path = std::env::temp_dir().join(format!(
        "soma-capture-{}-{ts}-{seq}.img",
        std::process::id()
    ));
    let clean_out_path = super::clean_display_path(&out_path);
    let output = if let Some(helper) = super::win_capture_cs::ensure_default_capture_helper_exe() {
        Command::new(helper)
            .args([mode, &clean_out_path])
            .creation_flags(CREATE_NO_WINDOW)
            .env("NO_COLOR", "1")
            .output()
    } else {
        let script = if mode == "fullscreen" {
            super::win_scripts::WIN_CAPTURE_FULLSCREEN_SCRIPT
        } else {
            super::win_scripts::WIN_CAPTURE_REGION_SCRIPT
        };
        Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .env("NO_COLOR", "1")
            .env("SOMA_CAPTURE_OUT", &clean_out_path)
            .output()
    };
    let out = match output {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            let _ = std::fs::remove_file(&out_path);
            return CaptureScreenshotResponse {
                supported: true,
                error: Some(strip_ansi_escapes(&String::from_utf8_lossy(&o.stderr))),
                ..Default::default()
            };
        }
        Err(err) => {
            let _ = std::fs::remove_file(&out_path);
            return CaptureScreenshotResponse {
                error: Some(err.to_string()),
                ..Default::default()
            };
        }
    };
    let img_bytes = match std::fs::metadata(&out_path) {
        Ok(meta) => {
            if meta.len() == 0 {
                let _ = std::fs::remove_file(&out_path);
                return CaptureScreenshotResponse {
                    ok: true,
                    supported: true,
                    cancelled: true,
                    ..Default::default()
                };
            }
            if meta.len() > axon_protocol::MAX_INLINE_IMAGE_BYTES as u64 {
                let _ = std::fs::remove_file(&out_path);
                return CaptureScreenshotResponse {
                    supported: true,
                    error: Some("captured screenshot exceeds 8 MiB inline image limit".into()),
                    ..Default::default()
                };
            }
            let res = std::fs::read(&out_path);
            let _ = std::fs::remove_file(&out_path);
            match res {
                Ok(bytes) if bytes.is_empty() => {
                    return CaptureScreenshotResponse {
                        ok: true,
                        supported: true,
                        cancelled: true,
                        ..Default::default()
                    };
                }
                Ok(bytes) => bytes,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return CaptureScreenshotResponse {
                        ok: true,
                        supported: true,
                        cancelled: true,
                        ..Default::default()
                    };
                }
                Err(err) => {
                    return CaptureScreenshotResponse {
                        supported: true,
                        error: Some(format!("failed to read captured screenshot: {err}")),
                        ..Default::default()
                    };
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&out_path);
            return CaptureScreenshotResponse {
                ok: true,
                supported: true,
                cancelled: true,
                ..Default::default()
            };
        }
        Err(err) => {
            let _ = std::fs::remove_file(&out_path);
            return CaptureScreenshotResponse {
                supported: true,
                error: Some(format!("failed to inspect captured screenshot: {err}")),
                ..Default::default()
            };
        }
    };
    if img_bytes.len() > axon_protocol::MAX_INLINE_IMAGE_BYTES {
        return CaptureScreenshotResponse {
            supported: true,
            error: Some("captured screenshot exceeds 8 MiB inline image limit".into()),
            ..Default::default()
        };
    }
    let (media_type, ext) = detect_capture_image_format(&img_bytes);
    let filename = format!("screenshot-{ts}.{ext}");
    let (width, height) = parse_dims(&String::from_utf8_lossy(&out.stdout));
    CaptureScreenshotResponse {
        ok: true,
        supported: true,
        media_type: Some(media_type.into()),
        filename: Some(filename),
        width,
        height,
        data_base64: Some(axon_protocol::base64_encode(&img_bytes)),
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
    use super::win_capture_cs::CREATE_NO_WINDOW;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    match Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            super::win_scripts::WIN_NOTIFY_SCRIPT,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .env("NO_COLOR", "1")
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
            error: Some(strip_ansi_escapes(&String::from_utf8_lossy(&out.stderr))),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_capture_image_format_handles_png_and_jpeg() {
        assert_eq!(
            detect_capture_image_format(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            ("image/png", "png")
        );
        assert_eq!(
            detect_capture_image_format(&[0xFF, 0xD8, 0xFF, 0xE0]),
            ("image/jpeg", "jpg")
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_capture_fallback_scripts_avoid_format_bug() {
        for (name, script) in [
            (
                "fullscreen",
                super::super::win_scripts::WIN_CAPTURE_FULLSCREEN_SCRIPT,
            ),
            (
                "region",
                super::super::win_scripts::WIN_CAPTURE_REGION_SCRIPT,
            ),
        ] {
            assert!(
                !script.contains("Out.Write(\"{0}x{1}\" -f"),
                "{name} script must not trigger PowerShell Out.Write -f precedence bug"
            );
            if name == "region" {
                assert!(script.contains("GraphicsUnit]::Pixel"));
                assert!(script.contains("AutoScaleMode]::None"));
                assert!(!script.contains("$form.BackgroundImage"));
            }
        }
    }

    #[test]
    fn normalize_windows_dialog_dir_strips_verbatim_prefixes() {
        assert_eq!(
            normalize_windows_dialog_dir(r"\\?\D:\DSH program\axon-soma"),
            r"D:\DSH program\axon-soma"
        );
        assert_eq!(
            normalize_windows_dialog_dir(r"\\?\UNC\server\share\proj"),
            r"\\server\share\proj"
        );
        assert_eq!(
            normalize_windows_dialog_dir("D:/projects/demo"),
            r"D:\projects\demo"
        );
        assert_eq!(
            normalize_windows_dialog_dir(r"\\?\unc\server\share\测试 空格"),
            r"\\server\share\测试 空格"
        );
        assert_eq!(
            normalize_windows_dialog_dir("//?/C:/with spaces/测试"),
            r"C:\with spaces\测试"
        );
        assert_eq!(
            normalize_windows_dialog_dir("//?/UNC/server/share/dir"),
            r"\\server\share\dir"
        );
    }

    #[test]
    fn strip_ansi_escapes_removes_csi_color_sequences() {
        let raw = "\x1b[31;1mException calling \"ShowDialog\":\x1b[0m \x1b[36;1m参数错误。\x1b[0m";
        assert_eq!(
            strip_ansi_escapes(raw),
            "Exception calling \"ShowDialog\": 参数错误。"
        );
        assert_eq!(strip_ansi_escapes("\x1b]0;title\x07boom"), "boom");
        assert_eq!(
            strip_ansi_escapes("\x1b]8;;https://x\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
    }
}
