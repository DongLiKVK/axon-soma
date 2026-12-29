pub(super) const WIN_PICK_FOLDER_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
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
    $init = [string]$env:SOMA_PICK_INITIAL_DIR
    if ($init) {
        if ($init.StartsWith('\\?\UNC\', [System.StringComparison]::OrdinalIgnoreCase)) {
            $init = '\\' + $init.Substring(8)
        } elseif ($init.StartsWith('\\?\')) {
            $init = $init.Substring(4)
        }
        $init = $init.Replace('/', '\').Trim()
        try {
            if ($init -and (Test-Path -LiteralPath $init -PathType Container)) {
                $resolved = (Get-Item -LiteralPath $init).FullName
                if ($resolved.StartsWith('\\?\UNC\', [System.StringComparison]::OrdinalIgnoreCase)) {
                    $resolved = '\\' + $resolved.Substring(8)
                } elseif ($resolved.StartsWith('\\?\')) {
                    $resolved = $resolved.Substring(4)
                }
                if ($dlg.PSObject.Properties['InitialDirectory']) {
                    $dlg.InitialDirectory = $resolved
                }
                $dlg.SelectedPath = $resolved
            }
        } catch {
            if ($dlg.PSObject.Properties['InitialDirectory']) {
                $dlg.InitialDirectory = ''
            }
            $dlg.SelectedPath = ''
        }
    }
    $result = $null
    try {
        $result = $dlg.ShowDialog($owner)
    } catch {
        if ($dlg.PSObject.Properties['InitialDirectory']) {
            $dlg.InitialDirectory = ''
        }
        $dlg.SelectedPath = ''
        $result = $dlg.ShowDialog($owner)
    }
    if ($result -eq [System.Windows.Forms.DialogResult]::OK -and $dlg.SelectedPath) {
        [Console]::Out.Write($dlg.SelectedPath)
    }
} finally {
    $owner.Close()
    $owner.Dispose()
}
"#;

pub(super) const WIN_CAPTURE_FULLSCREEN_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$outPath = $env:SOMA_CAPTURE_OUT
if (-not $outPath) { exit 2 }
$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
if ($bounds.Width -le 0 -or $bounds.Height -le 0) { exit 3 }
function Save-SomaCapture($bitmap, $path) {
    $maxBytes = 8 * 1024 * 1024
    $bitmap.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    if ((Get-Item -LiteralPath $path).Length -le $maxBytes) { return }
    $jpegCodec = [System.Drawing.Imaging.ImageCodecInfo]::GetImageEncoders() |
        Where-Object { $_.MimeType -eq 'image/jpeg' } |
        Select-Object -First 1
    if (-not $jpegCodec) {
        throw 'captured screenshot exceeds 8 MiB inline image limit and JPEG encoder is unavailable'
    }
    foreach ($q in @([int64]88, [int64]75)) {
        $ep = New-Object System.Drawing.Imaging.EncoderParameters(1)
        try {
            $ep.Param[0] = New-Object System.Drawing.Imaging.EncoderParameter([System.Drawing.Imaging.Encoder]::Quality, $q)
            $bitmap.Save($path, $jpegCodec, $ep)
        } finally {
            $ep.Dispose()
        }
        if ((Get-Item -LiteralPath $path).Length -le $maxBytes) { return }
    }
    throw 'captured screenshot exceeds 8 MiB inline image limit'
}
$bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$g = [System.Drawing.Graphics]::FromImage($bmp)
try {
    $g.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bounds.Size, [System.Drawing.CopyPixelOperation]::SourceCopy)
    Save-SomaCapture $bmp $outPath
    [Console]::Out.Write("$($bounds.Width)x$($bounds.Height)")
} finally {
    $g.Dispose()
    $bmp.Dispose()
}
"#;

pub(super) const WIN_CAPTURE_REGION_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$outPath = $env:SOMA_CAPTURE_OUT
if (-not $outPath) { exit 2 }
$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
if ($bounds.Width -le 0 -or $bounds.Height -le 0) { exit 3 }

$fullRect = New-Object System.Drawing.Rectangle(0, 0, $bounds.Width, $bounds.Height)
$full = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$fg = [System.Drawing.Graphics]::FromImage($full)
$fg.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bounds.Size, [System.Drawing.CopyPixelOperation]::SourceCopy)
$fg.Dispose()

$dim = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$dg = [System.Drawing.Graphics]::FromImage($dim)
$dg.DrawImage($full, $fullRect, $fullRect, [System.Drawing.GraphicsUnit]::Pixel)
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
$form.AutoScaleMode = [System.Windows.Forms.AutoScaleMode]::None
$form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$form.Bounds = $bounds
$form.BackColor = [System.Drawing.Color]::Black
$form.TopMost = $true
$form.ShowInTaskbar = $false
$form.Cursor = [System.Windows.Forms.Cursors]::Cross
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
    $e.Graphics.DrawImage($dim, $fullRect, $fullRect, [System.Drawing.GraphicsUnit]::Pixel)
    if ($state.Rect.Width -gt 0 -and $state.Rect.Height -gt 0) {
        $e.Graphics.DrawImage($full, $state.Rect, $state.Rect, [System.Drawing.GraphicsUnit]::Pixel)
        $e.Graphics.DrawRectangle($pen, $state.Rect)
        $txt = "$($state.Rect.Width) x $($state.Rect.Height) (Esc 取消)"
        $sz = $e.Graphics.MeasureString($txt, $labelFont)
        $tx = $state.Rect.X
        $ty = [Math]::Max(4, $state.Rect.Y - [int]$sz.Height - 8)
        $e.Graphics.FillRectangle($labelBg, $tx, $ty, [int]$sz.Width + 10, [int]$sz.Height + 4)
        $e.Graphics.DrawString($txt, $labelFont, $labelFg, $tx + 5, $ty + 2)
    }
})

function Save-SomaCapture($bitmap, $path) {
    $maxBytes = 8 * 1024 * 1024
    $bitmap.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    if ((Get-Item -LiteralPath $path).Length -le $maxBytes) { return }
    $jpegCodec = [System.Drawing.Imaging.ImageCodecInfo]::GetImageEncoders() |
        Where-Object { $_.MimeType -eq 'image/jpeg' } |
        Select-Object -First 1
    if (-not $jpegCodec) {
        throw 'captured screenshot exceeds 8 MiB inline image limit and JPEG encoder is unavailable'
    }
    foreach ($q in @([int64]88, [int64]75)) {
        $ep = New-Object System.Drawing.Imaging.EncoderParameters(1)
        try {
            $ep.Param[0] = New-Object System.Drawing.Imaging.EncoderParameter([System.Drawing.Imaging.Encoder]::Quality, $q)
            $bitmap.Save($path, $jpegCodec, $ep)
        } finally {
            $ep.Dispose()
        }
        if ((Get-Item -LiteralPath $path).Length -le $maxBytes) { return }
    }
    throw 'captured screenshot exceeds 8 MiB inline image limit'
}
try {
    [void]$form.ShowDialog()
    if ($state.Confirmed -and $state.Rect.Width -ge 4 -and $state.Rect.Height -ge 4) {
        $r = $state.Rect
        $crop = New-Object System.Drawing.Bitmap($r.Width, $r.Height)
        $cg = [System.Drawing.Graphics]::FromImage($crop)
        try {
            $cg.DrawImage($full, (New-Object System.Drawing.Rectangle(0, 0, $r.Width, $r.Height)), $r, [System.Drawing.GraphicsUnit]::Pixel)
            Save-SomaCapture $crop $outPath
            [Console]::Out.Write("$($r.Width)x$($r.Height)")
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

pub(super) const WIN_NOTIFY_SCRIPT: &str = r#"
if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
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
