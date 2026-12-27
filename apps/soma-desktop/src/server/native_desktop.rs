use std::time::{SystemTime, UNIX_EPOCH};

use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use serde::{Deserialize, Serialize};

use crate::DesktopError;
use crate::security::WINDOW_EVENT_MAX_BODY_BYTES;

use super::{DesktopBody, error_response, json_response, read_body_with_limit};

const MAX_PICK_INITIAL_DIR_LEN: usize = 4096;
const MAX_CAPTURE_PNG_BYTES: usize = 16 * 1024 * 1024;
const MAX_NOTIFY_TITLE_CHARS: usize = 120;
const MAX_NOTIFY_BODY_CHARS: usize = 400;
const MAX_NOTIFY_TAG_CHARS: usize = 64;

#[cfg(target_os = "windows")]
const WIN_PICK_FOLDER_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$owner = New-Object System.Windows.Forms.Form
$owner.TopMost = $true
$owner.StartPosition = 'Manual'
$owner.Location = New-Object System.Drawing.Point(-32000, -32000)
$owner.Size = New-Object System.Drawing.Size(1, 1)
$owner.ShowInTaskbar = $false
$owner.Show()
$owner.Activate()
try {
    $dlg = New-Object System.Windows.Forms.FolderBrowserDialog
    $dlg.Description = '选择 Axon Soma 工作区文件夹'
    if ($dlg.PSObject.Properties['UseDescriptionForTitle']) {
        $dlg.UseDescriptionForTitle = $true
    }
    $dlg.ShowNewFolderButton = $true
    $init = $env:SOMA_PICK_INITIAL_DIR
    if ($init -and (Test-Path -LiteralPath $init -PathType Container)) {
        $dlg.SelectedPath = $init
    }
    if ($dlg.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK -and $dlg.SelectedPath) {
        [Console]::Out.Write($dlg.SelectedPath)
    }
} finally {
    $owner.Close()
    $owner.Dispose()
}
"#;

#[cfg(target_os = "windows")]
const WIN_CAPTURE_FULLSCREEN_SCRIPT: &str = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$outPath = $env:SOMA_CAPTURE_OUT
if (-not $outPath) { exit 2 }
$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
if ($bounds.Width -le 0 -or $bounds.Height -le 0) { exit 3 }
$bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$g = [System.Drawing.Graphics]::FromImage($bmp)
try {
    $g.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bounds.Size)
    $bmp.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
    [Console]::Out.Write("{0}x{1}" -f $bounds.Width, $bounds.Height)
} finally {
    $g.Dispose()
    $bmp.Dispose()
}
"#;

#[cfg(target_os = "windows")]
const WIN_CAPTURE_REGION_SCRIPT: &str = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$outPath = $env:SOMA_CAPTURE_OUT
if (-not $outPath) { exit 2 }
$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
if ($bounds.Width -le 0 -or $bounds.Height -le 0) { exit 3 }

$full = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$fg = [System.Drawing.Graphics]::FromImage($full)
$fg.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bounds.Size)
$fg.Dispose()

$dim = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$dg = [System.Drawing.Graphics]::FromImage($dim)
$dg.DrawImage($full, 0, 0)
$shade = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(110, 0, 0, 0))
$dg.FillRectangle($shade, 0, 0, $bounds.Width, $bounds.Height)
$shade.Dispose()
$dg.Dispose()

$state = @{
    Dragging = $false
    StartPt = [System.Drawing.Point]::Empty
    CurPt = [System.Drawing.Point]::Empty
    Rect = [System.Drawing.Rectangle]::Empty
    Confirmed = $false
}

$form = New-Object System.Windows.Forms.Form
$form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$form.Bounds = $bounds
$form.TopMost = $true
$form.ShowInTaskbar = $false
$form.Cursor = [System.Windows.Forms.Cursors]::Cross
$form.BackgroundImage = $dim
$form.BackgroundImageLayout = [System.Windows.Forms.ImageLayout]::None
$form.KeyPreview = $true
$pi = $form.GetType().GetProperty('DoubleBuffered', [System.Reflection.BindingFlags]'Instance,NonPublic')
if ($pi) { $pi.SetValue($form, $true, $null) }

$pen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(240, 232, 82, 26), 2)
$labelFont = New-Object System.Drawing.Font('Segoe UI', 9.5, [System.Drawing.FontStyle]::Bold)
$labelBg = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(215, 20, 20, 24))
$labelFg = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::White)

$form.Add_KeyDown({
    param($s, $e)
    if ($e.KeyCode -eq [System.Windows.Forms.Keys]::Escape) {
        $state.Confirmed = $false
        $s.Close()
    }
})
$form.Add_MouseDown({
    param($s, $e)
    if ($e.Button -eq [System.Windows.Forms.MouseButtons]::Right) {
        $state.Confirmed = $false
        $s.Close()
        return
    }
    if ($e.Button -eq [System.Windows.Forms.MouseButtons]::Left) {
        $state.Dragging = $true
        $state.StartPt = $e.Location
        $state.CurPt = $e.Location
        $state.Rect = [System.Drawing.Rectangle]::Empty
    }
})
$form.Add_MouseMove({
    param($s, $e)
    if (-not $state.Dragging) { return }
    $state.CurPt = $e.Location
    $x = [Math]::Min($state.StartPt.X, $state.CurPt.X)
    $y = [Math]::Min($state.StartPt.Y, $state.CurPt.Y)
    $w = [Math]::Abs($state.CurPt.X - $state.StartPt.X)
    $h = [Math]::Abs($state.CurPt.Y - $state.StartPt.Y)
    $state.Rect = New-Object System.Drawing.Rectangle($x, $y, $w, $h)
    $s.Invalidate()
})
$form.Add_MouseUp({
    param($s, $e)
    if (-not $state.Dragging) { return }
    $state.Dragging = $false
    if ($state.Rect.Width -ge 4 -and $state.Rect.Height -ge 4) {
        $state.Confirmed = $true
    }
    $s.Close()
})
$form.Add_Paint({
    param($s, $e)
    if ($state.Rect.Width -gt 0 -and $state.Rect.Height -gt 0) {
        $e.Graphics.DrawImage($full, $state.Rect, $state.Rect, [System.Drawing.GraphicsUnit]::Pixel)
        $e.Graphics.DrawRectangle($pen, $state.Rect)
        $txt = "{0} x {1} (Esc 取消)" -f $state.Rect.Width, $state.Rect.Height
        $sz = $e.Graphics.MeasureString($txt, $labelFont)
        $tx = $state.Rect.X
        $ty = [Math]::Max(4, $state.Rect.Y - [int]$sz.Height - 8)
        $e.Graphics.FillRectangle($labelBg, $tx, $ty, [int]$sz.Width + 10, [int]$sz.Height + 4)
        $e.Graphics.DrawString($txt, $labelFont, $labelFg, $tx + 5, $ty + 2)
    }
})

try {
    [void]$form.ShowDialog()
    if ($state.Confirmed -and $state.Rect.Width -ge 4 -and $state.Rect.Height -ge 4) {
        $r = $state.Rect
        $crop = New-Object System.Drawing.Bitmap($r.Width, $r.Height)
        $cg = [System.Drawing.Graphics]::FromImage($crop)
        try {
            $cg.DrawImage($full, (New-Object System.Drawing.Rectangle(0, 0, $r.Width, $r.Height)), $r, [System.Drawing.GraphicsUnit]::Pixel)
            $crop.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
            [Console]::Out.Write("{0}x{1}" -f $r.Width, $r.Height)
        } finally {
            $cg.Dispose()
            $crop.Dispose()
        }
    }
} finally {
    $pen.Dispose()
    $labelFont.Dispose()
    $labelBg.Dispose()
    $labelFg.Dispose()
    $form.Dispose()
    $dim.Dispose()
    $full.Dispose()
}
"#;

#[cfg(target_os = "windows")]
const WIN_NOTIFY_SCRIPT: &str = r#"
$title = $env:SOMA_TOAST_TITLE
$body = $env:SOMA_TOAST_BODY
if (-not $title) { exit 2 }
$sent = $false
try {
    [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
    [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
    $tEsc = [System.Security.SecurityElement]::Escape($title)
    $bEsc = [System.Security.SecurityElement]::Escape([string]$body)
    $xmlStr = "<toast><visual><binding template='ToastGeneric'><text>$tEsc</text><text>$bEsc</text></binding></visual></toast>"
    $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
    $xml.LoadXml($xmlStr)
    $toast = New-Object Windows.UI.Notifications.ToastNotification $xml
    $appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
    [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
    $sent = $true
} catch {
    $sent = $false
}
if (-not $sent) {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    $ni = New-Object System.Windows.Forms.NotifyIcon
    $ni.Icon = [System.Drawing.SystemIcons]::Information
    $ni.BalloonTipTitle = $title
    $ni.BalloonTipText = $(if ($body) { $body } else { 'Axon Soma' })
    $ni.Visible = $true
    $ni.ShowBalloonTip(4000)
    Start-Sleep -Milliseconds 1200
    $ni.Dispose()
}
"#;

#[derive(Debug, Default, Deserialize)]
struct PickFolderRequest {
    #[serde(default)]
    initial_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct PickFolderResponse {
    ok: bool,
    supported: bool,
    cancelled: bool,
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CaptureScreenshotRequest {
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Debug, Serialize)]
struct CaptureScreenshotResponse {
    ok: bool,
    supported: bool,
    cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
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

#[derive(Debug, Serialize)]
struct NotifyResponse {
    ok: bool,
    dispatched: bool,
    supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

#[cfg(target_os = "windows")]
fn parse_dims(raw: &str) -> (Option<u32>, Option<u32>) {
    let trimmed = raw.trim();
    if let Some((w, h)) = trimmed.split_once('x') {
        let wp = w.trim().parse::<u32>().ok();
        let hp = h.trim().parse::<u32>().ok();
        return (wp, hp);
    }
    (None, None)
}

pub(super) async fn handle_pick_folder(req: Request<Incoming>) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let parsed: PickFolderRequest = if bytes.is_empty() {
        PickFolderRequest::default()
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(val) => val,
            Err(err) => {
                return error_response(DesktopError::InvalidRequest(format!(
                    "invalid JSON body: {err}"
                )));
            }
        }
    };

    if let Some(dir) = parsed.initial_dir.as_deref()
        && (dir.contains('\0') || dir.len() > MAX_PICK_INITIAL_DIR_LEN)
    {
        return error_response(DesktopError::InvalidRequest(
            "invalid initial_dir".to_string(),
        ));
    }

    let initial_dir = parsed
        .initial_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    match tokio::task::spawn_blocking(move || pick_folder_blocking(initial_dir)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io("folder picker task failed".to_string())),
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
            WIN_PICK_FOLDER_SCRIPT,
        ]);
        if let Some(dir) = initial_dir.as_deref() {
            cmd.env("SOMA_PICK_INITIAL_DIR", dir);
        } else {
            cmd.env_remove("SOMA_PICK_INITIAL_DIR");
        }
        cmd.output()
    };

    let output = match run_shell("pwsh.exe") {
        Ok(out) => Ok(out),
        Err(_) => run_shell("powershell.exe"),
    };

    match output {
        Ok(out) if out.status.success() => {
            let selected = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if selected.is_empty() {
                PickFolderResponse {
                    ok: true,
                    supported: true,
                    cancelled: true,
                    path: None,
                    error: None,
                }
            } else {
                PickFolderResponse {
                    ok: true,
                    supported: true,
                    cancelled: false,
                    path: Some(selected),
                    error: None,
                }
            }
        }
        Ok(out) => PickFolderResponse {
            ok: false,
            supported: true,
            cancelled: false,
            path: None,
            error: Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        },
        Err(err) => PickFolderResponse {
            ok: false,
            supported: false,
            cancelled: false,
            path: None,
            error: Some(err.to_string()),
        },
    }
}

#[cfg(not(target_os = "windows"))]
fn pick_folder_blocking(_initial_dir: Option<String>) -> PickFolderResponse {
    PickFolderResponse {
        ok: false,
        supported: false,
        cancelled: false,
        path: None,
        error: Some("native folder picker unavailable on this platform".to_string()),
    }
}

pub(super) async fn handle_capture_screenshot(req: Request<Incoming>) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let parsed: CaptureScreenshotRequest = if bytes.is_empty() {
        CaptureScreenshotRequest::default()
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(val) => val,
            Err(err) => {
                return error_response(DesktopError::InvalidRequest(format!(
                    "invalid JSON body: {err}"
                )));
            }
        }
    };

    let mode = parsed
        .mode
        .as_deref()
        .unwrap_or("region")
        .trim()
        .to_ascii_lowercase();
    if mode != "region" && mode != "fullscreen" {
        return error_response(DesktopError::InvalidRequest(
            "mode must be 'region' or 'fullscreen'".to_string(),
        ));
    }

    match tokio::task::spawn_blocking(move || capture_screenshot_blocking(&mode)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io(
            "screenshot capture task failed".to_string(),
        )),
    }
}

#[cfg(target_os = "windows")]
fn capture_screenshot_blocking(mode: &str) -> CaptureScreenshotResponse {
    use std::fs;
    use std::process::Command;

    let ts = now_unix_ms();
    let filename = format!("screenshot-{ts}.png");
    let out_path =
        std::env::temp_dir().join(format!("soma-capture-{}-{ts}.png", std::process::id()));
    let script = if mode == "fullscreen" {
        WIN_CAPTURE_FULLSCREEN_SCRIPT
    } else {
        WIN_CAPTURE_REGION_SCRIPT
    };

    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .env("SOMA_CAPTURE_OUT", &out_path)
        .output();

    let raw_bytes = fs::read(&out_path);
    let _ = fs::remove_file(&out_path);

    let out = match output {
        Ok(o) => o,
        Err(err) => {
            return CaptureScreenshotResponse {
                ok: false,
                supported: false,
                cancelled: false,
                media_type: None,
                filename: None,
                width: None,
                height: None,
                data_base64: None,
                error: Some(err.to_string()),
            };
        }
    };

    if !out.status.success() {
        return CaptureScreenshotResponse {
            ok: false,
            supported: true,
            cancelled: false,
            media_type: None,
            filename: None,
            width: None,
            height: None,
            data_base64: None,
            error: Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        };
    }

    let Ok(png_bytes) = raw_bytes else {
        return CaptureScreenshotResponse {
            ok: true,
            supported: true,
            cancelled: true,
            media_type: None,
            filename: None,
            width: None,
            height: None,
            data_base64: None,
            error: None,
        };
    };

    if png_bytes.is_empty() {
        return CaptureScreenshotResponse {
            ok: true,
            supported: true,
            cancelled: true,
            media_type: None,
            filename: None,
            width: None,
            height: None,
            data_base64: None,
            error: None,
        };
    }

    if png_bytes.len() > MAX_CAPTURE_PNG_BYTES {
        return CaptureScreenshotResponse {
            ok: false,
            supported: true,
            cancelled: false,
            media_type: None,
            filename: None,
            width: None,
            height: None,
            data_base64: None,
            error: Some("captured screenshot exceeds 16 MiB limit".to_string()),
        };
    }

    let (width, height) = parse_dims(&String::from_utf8_lossy(&out.stdout));
    CaptureScreenshotResponse {
        ok: true,
        supported: true,
        cancelled: false,
        media_type: Some("image/png".to_string()),
        filename: Some(filename),
        width,
        height,
        data_base64: Some(axon_protocol::base64_encode(&png_bytes)),
        error: None,
    }
}

#[cfg(not(target_os = "windows"))]
fn capture_screenshot_blocking(_mode: &str) -> CaptureScreenshotResponse {
    let _ = (MAX_CAPTURE_PNG_BYTES, now_unix_ms());
    CaptureScreenshotResponse {
        ok: false,
        supported: false,
        cancelled: false,
        media_type: None,
        filename: None,
        width: None,
        height: None,
        data_base64: None,
        error: Some("native screenshot capture unavailable on this platform".to_string()),
    }
}

pub(super) async fn handle_notify(req: Request<Incoming>) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let parsed: NotifyRequest = match serde_json::from_slice(&bytes) {
        Ok(val) => val,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid JSON body: {err}"
            )));
        }
    };

    let title = sanitize_single_line(&parsed.title, MAX_NOTIFY_TITLE_CHARS);
    if title.is_empty() {
        return error_response(DesktopError::InvalidRequest(
            "notification title must not be empty".to_string(),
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
                dispatched: false,
                supported: cfg!(target_os = "windows"),
                tag,
                error: None,
            },
        );
    }

    match tokio::task::spawn_blocking(move || notify_blocking(title, body, tag)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io("notification task failed".to_string())),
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
            WIN_NOTIFY_SCRIPT,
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
            ok: false,
            dispatched: false,
            supported: true,
            tag,
            error: Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        },
        Err(err) => NotifyResponse {
            ok: false,
            dispatched: false,
            supported: false,
            tag,
            error: Some(err.to_string()),
        },
    }
}

#[cfg(not(target_os = "windows"))]
fn notify_blocking(_title: String, _body: String, tag: Option<String>) -> NotifyResponse {
    NotifyResponse {
        ok: false,
        dispatched: false,
        supported: false,
        tag,
        error: Some("native desktop notification unavailable on this platform".to_string()),
    }
}

// ============================================================================
// Workspace Tree, Git Overview & Reveal-in-Explorer Endpoints
// ============================================================================

const MAX_TREE_ENTRIES: usize = 300;
const SKIP_TREE_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    ".next",
    ".turbo",
];

#[derive(Debug, Serialize)]
struct WorkspaceTreeEntry {
    name: String,
    path: String,
    is_dir: bool,
    size_bytes: u64,
}

#[derive(Debug, Serialize)]
struct WorkspaceTreeResponse {
    ok: bool,
    workspace_root: String,
    dir: String,
    entries: Vec<WorkspaceTreeEntry>,
    truncated: bool,
}

#[derive(Debug, Serialize)]
struct WorkspaceWorktreeEntry {
    path: String,
    head: Option<String>,
    branch: Option<String>,
    is_main: bool,
}

#[derive(Debug, Serialize)]
struct WorkspaceGitInfoResponse {
    ok: bool,
    workspace_root: String,
    is_git: bool,
    branch: Option<String>,
    head_sha: Option<String>,
    changed_count: usize,
    staged_count: usize,
    untracked_count: usize,
    worktrees: Vec<WorkspaceWorktreeEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct RevealPathRequest {
    #[serde(default)]
    rel_path: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct RevealPathResponse {
    ok: bool,
    revealed: bool,
    supported: bool,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn clean_display_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    }
}

fn validate_and_resolve_rel_path(
    workspace_root: &std::path::Path,
    rel: &str,
) -> Result<(std::path::PathBuf, String), DesktopError> {
    if rel.contains('\0') {
        return Err(DesktopError::InvalidRequest(
            "path must not contain NUL bytes".to_string(),
        ));
    }
    let canon_root = std::fs::canonicalize(workspace_root)
        .map_err(|err| DesktopError::Io(format!("cannot resolve workspace root: {err}")))?;
    let trimmed = rel.trim().replace('\\', "/");
    let stripped = trimmed.trim_start_matches("./").trim_matches('/');
    if stripped.is_empty() {
        return Ok((canon_root, String::new()));
    }
    if stripped.starts_with('/') || (stripped.len() >= 2 && stripped.as_bytes()[1] == b':') {
        return Err(DesktopError::InvalidRequest(
            "absolute path is not allowed; pass a workspace-relative path".to_string(),
        ));
    }
    for part in stripped.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(DesktopError::InvalidRequest(
                "parent directory traversal ('..') is forbidden".to_string(),
            ));
        }
    }
    let joined = canon_root.join(stripped);
    let canon_target = std::fs::canonicalize(&joined)
        .map_err(|_| DesktopError::InvalidRequest(format!("path does not exist: {stripped}")))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(DesktopError::InvalidRequest(
            "path escapes workspace root".to_string(),
        ));
    }
    let rel_norm = canon_target
        .strip_prefix(&canon_root)
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_else(|_| stripped.to_string());
    Ok((canon_target, rel_norm))
}

fn parse_tree_query(query: &str) -> (String, bool) {
    let mut dir = String::new();
    let mut show_hidden = false;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "dir" => dir = v.into_owned(),
            "show_hidden" => {
                show_hidden = v == "1" || v.eq_ignore_ascii_case("true");
            }
            _ => {}
        }
    }
    (dir, show_hidden)
}

pub(super) async fn handle_workspace_tree(
    workspace_root: std::path::PathBuf,
    query: &str,
) -> Response<DesktopBody> {
    let (raw_dir, show_hidden) = parse_tree_query(query);
    let (target_dir, norm_dir) = match validate_and_resolve_rel_path(&workspace_root, &raw_dir) {
        Ok(pair) => pair,
        Err(err) => return error_response(err),
    };

    let ws_display = clean_display_path(&workspace_root);
    match tokio::task::spawn_blocking(move || {
        read_workspace_tree_blocking(
            &workspace_root,
            &target_dir,
            &norm_dir,
            show_hidden,
            ws_display,
        )
    })
    .await
    {
        Ok(Ok(resp)) => json_response(StatusCode::OK, &resp),
        Ok(Err(err)) => error_response(err),
        Err(_) => error_response(DesktopError::Io("workspace tree task failed".to_string())),
    }
}

fn read_workspace_tree_blocking(
    workspace_root: &std::path::Path,
    target_dir: &std::path::Path,
    norm_dir: &str,
    show_hidden: bool,
    ws_display: String,
) -> Result<WorkspaceTreeResponse, DesktopError> {
    let canon_root = std::fs::canonicalize(workspace_root)
        .map_err(|err| DesktopError::Io(format!("cannot resolve workspace root: {err}")))?;
    if !target_dir.is_dir() {
        return Err(DesktopError::InvalidRequest(format!(
            "target is not a directory: {norm_dir}"
        )));
    }

    let read_dir = std::fs::read_dir(target_dir)
        .map_err(|err| DesktopError::Io(format!("read_dir failed: {err}")))?;

    let mut entries = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
            continue;
        };
        let is_dir = if meta.file_type().is_symlink() {
            std::fs::canonicalize(&entry_path)
                .ok()
                .filter(|c| c.starts_with(&canon_root))
                .is_some_and(|c| c.is_dir())
        } else {
            meta.is_dir()
        };
        if !show_hidden && is_dir && SKIP_TREE_DIRS.contains(&name.as_str()) {
            continue;
        }
        if meta.file_type().is_symlink() {
            let Ok(canon_entry) = std::fs::canonicalize(&entry_path) else {
                continue;
            };
            if !canon_entry.starts_with(&canon_root) {
                continue;
            }
        }
        let rel_path = if norm_dir.is_empty() {
            name.clone()
        } else {
            format!("{norm_dir}/{name}")
        };
        let size_bytes = if is_dir { 0 } else { meta.len() };
        entries.push(WorkspaceTreeEntry {
            name,
            path: rel_path,
            is_dir,
            size_bytes,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = entries.len() > MAX_TREE_ENTRIES;
    entries.truncate(MAX_TREE_ENTRIES);

    Ok(WorkspaceTreeResponse {
        ok: true,
        workspace_root: ws_display,
        dir: norm_dir.to_string(),
        entries,
        truncated,
    })
}

fn run_git_readonly(root: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_worktrees_porcelain(
    raw: &str,
    main_root: &std::path::Path,
) -> Vec<WorkspaceWorktreeEntry> {
    let main_norm = clean_display_path(
        &std::fs::canonicalize(main_root).unwrap_or_else(|_| main_root.to_path_buf()),
    )
    .replace('\\', "/")
    .to_lowercase();
    let mut list = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_head: Option<String> = None;
    let mut cur_branch: Option<String> = None;

    let flush = |list: &mut Vec<WorkspaceWorktreeEntry>,
                 p: &mut Option<String>,
                 h: &mut Option<String>,
                 b: &mut Option<String>| {
        if let Some(path) = p.take() {
            let norm = path.replace('\\', "/").to_lowercase();
            let is_main = norm.trim_end_matches('/') == main_norm.trim_end_matches('/');
            list.push(WorkspaceWorktreeEntry {
                path,
                head: h.take(),
                branch: b.take(),
                is_main,
            });
        } else {
            *h = None;
            *b = None;
        }
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut list, &mut cur_path, &mut cur_head, &mut cur_branch);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("worktree ") {
            flush(&mut list, &mut cur_path, &mut cur_head, &mut cur_branch);
            cur_path = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("HEAD ") {
            let sha = rest.trim();
            cur_head = Some(sha.chars().take(7).collect());
        } else if let Some(rest) = trimmed.strip_prefix("branch ") {
            let b = rest.trim();
            cur_branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        }
    }
    flush(&mut list, &mut cur_path, &mut cur_head, &mut cur_branch);
    list
}

pub(super) async fn handle_workspace_git_info(
    workspace_root: std::path::PathBuf,
) -> Response<DesktopBody> {
    match tokio::task::spawn_blocking(move || probe_git_info_blocking(&workspace_root)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io(
            "workspace git info task failed".to_string(),
        )),
    }
}

fn probe_git_info_blocking(root: &std::path::Path) -> WorkspaceGitInfoResponse {
    let ws_display = clean_display_path(root);
    let is_git = run_git_readonly(root, &["rev-parse", "--is-inside-work-tree"])
        .is_some_and(|s| s.trim() == "true");
    if !is_git {
        return WorkspaceGitInfoResponse {
            ok: true,
            workspace_root: ws_display,
            is_git: false,
            branch: None,
            head_sha: None,
            changed_count: 0,
            staged_count: 0,
            untracked_count: 0,
            worktrees: Vec::new(),
        };
    }

    let branch = run_git_readonly(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .or_else(|| run_git_readonly(root, &["symbolic-ref", "--short", "HEAD"]))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let head_sha = run_git_readonly(root, &["rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut changed_count = 0usize;
    let mut staged_count = 0usize;
    let mut untracked_count = 0usize;
    if let Some(status) = run_git_readonly(root, &["status", "--porcelain"]) {
        for line in status.lines() {
            if line.len() < 2 {
                continue;
            }
            changed_count += 1;
            let bytes = line.as_bytes();
            if bytes[0] == b'?' && bytes[1] == b'?' {
                untracked_count += 1;
            } else if bytes[0] != b' ' {
                staged_count += 1;
            }
        }
    }

    let worktrees = run_git_readonly(root, &["worktree", "list", "--porcelain"])
        .map(|raw| parse_worktrees_porcelain(&raw, root))
        .unwrap_or_default();

    WorkspaceGitInfoResponse {
        ok: true,
        workspace_root: ws_display,
        is_git: true,
        branch,
        head_sha,
        changed_count,
        staged_count,
        untracked_count,
        worktrees,
    }
}

pub(super) async fn handle_reveal_path(
    workspace_root: std::path::PathBuf,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let parsed: RevealPathRequest = if bytes.is_empty() {
        RevealPathRequest::default()
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(val) => val,
            Err(err) => {
                return error_response(DesktopError::InvalidRequest(format!(
                    "invalid JSON body: {err}"
                )));
            }
        }
    };

    let rel = parsed.rel_path.unwrap_or_default();
    let (target, _) = match validate_and_resolve_rel_path(&workspace_root, &rel) {
        Ok(pair) => pair,
        Err(err) => return error_response(err),
    };
    let target_display = clean_display_path(&target);

    if parsed.dry_run {
        return json_response(
            StatusCode::OK,
            &RevealPathResponse {
                ok: true,
                revealed: false,
                supported: cfg!(target_os = "windows"),
                path: target_display,
                error: None,
            },
        );
    }

    match tokio::task::spawn_blocking(move || reveal_path_blocking(&target, target_display)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io("reveal path task failed".to_string())),
    }
}

#[cfg(target_os = "windows")]
fn reveal_path_blocking(target: &std::path::Path, display: String) -> RevealPathResponse {
    let mut cmd = std::process::Command::new("explorer.exe");
    let clean = clean_display_path(target);
    if target.is_file() {
        cmd.arg(format!("/select,{clean}"));
    } else {
        cmd.arg(clean);
    }
    match cmd.spawn() {
        Ok(_) => RevealPathResponse {
            ok: true,
            revealed: true,
            supported: true,
            path: display,
            error: None,
        },
        Err(err) => RevealPathResponse {
            ok: false,
            revealed: false,
            supported: true,
            path: display,
            error: Some(err.to_string()),
        },
    }
}

#[cfg(not(target_os = "windows"))]
fn reveal_path_blocking(_target: &std::path::Path, display: String) -> RevealPathResponse {
    RevealPathResponse {
        ok: false,
        revealed: false,
        supported: false,
        path: display,
        error: Some("reveal in file manager unavailable on this platform".to_string()),
    }
}
