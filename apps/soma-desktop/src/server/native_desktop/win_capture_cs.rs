use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CAPTURE_HELPER_EXE_NAME: &str = "axon-soma-screenshot-helper-v1.exe";
static COMPILE_LOCK: Mutex<()> = Mutex::new(());

const WINDOWS_CAPTURE_HELPER_CS: &str = r#"using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Windows.Forms;

internal static class SomaScreenshotHelper {
    private const long MaxBytes = 8388608;
    private static readonly IntPtr HwndTopMost = new IntPtr(-1);
    private const uint SwpShowWindow = 0x0040;

    [DllImport("user32.dll")]
    private static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("shcore.dll")]
    private static extern int SetProcessDpiAwareness(int awareness);
    [DllImport("user32.dll")]
    private static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")]
    private static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int x, int y, int cx, int cy, uint uFlags);

    private static void EnablePerMonitorDpiV2() {
        try { if (SetProcessDpiAwarenessContext(new IntPtr(-4))) return; } catch {}
        try { if (SetProcessDpiAwareness(2) == 0) return; } catch {}
        try { SetProcessDPIAware(); } catch {}
    }

    private static void SaveCapture(Bitmap bmp, string outPath) {
        bmp.Save(outPath, ImageFormat.Png);
        if (new FileInfo(outPath).Length <= MaxBytes) return;
        ImageCodecInfo jpegCodec = null;
        foreach (ImageCodecInfo codec in ImageCodecInfo.GetImageEncoders()) {
            if (string.Equals(codec.MimeType, "image/jpeg", StringComparison.OrdinalIgnoreCase)) {
                jpegCodec = codec;
                break;
            }
        }
        if (jpegCodec == null) {
            throw new InvalidOperationException("JPEG encoder unavailable and PNG exceeds 8 MiB limit");
        }
        long[] qualities = new long[] { 88L, 75L };
        foreach (long q in qualities) {
            using (EncoderParameters ep = new EncoderParameters(1)) {
                ep.Param[0] = new EncoderParameter(Encoder.Quality, q);
                bmp.Save(outPath, jpegCodec, ep);
            }
            if (new FileInfo(outPath).Length <= MaxBytes) return;
        }
        throw new InvalidOperationException("Captured screenshot exceeds 8 MiB inline image limit");
    }

    private sealed class CaptureOverlayForm : Form {
        private readonly Bitmap _full;
        private readonly Bitmap _dim;
        private readonly Rectangle _bounds;
        private readonly Rectangle _fullRect;
        private readonly Pen _pen = new Pen(Color.FromArgb(240, 232, 82, 26), 2f);
        private readonly Font _labelFont = new Font("Segoe UI", 9.5f, FontStyle.Bold);
        private readonly SolidBrush _labelBg = new SolidBrush(Color.FromArgb(215, 20, 20, 24));
        private readonly SolidBrush _labelFg = new SolidBrush(Color.White);
        private bool _dragging;
        private Point _startPt;

        public Rectangle SelectedRect { get; private set; }
        public bool Confirmed { get; private set; }

        public CaptureOverlayForm(Bitmap full, Bitmap dim, Rectangle bounds) {
            _full = full;
            _dim = dim;
            _bounds = bounds;
            _fullRect = new Rectangle(0, 0, bounds.Width, bounds.Height);
            DoubleBuffered = true;
            AutoScaleMode = AutoScaleMode.None;
            FormBorderStyle = FormBorderStyle.None;
            StartPosition = FormStartPosition.Manual;
            Bounds = bounds;
            BackColor = Color.Black;
            TopMost = true;
            ShowInTaskbar = false;
            Cursor = Cursors.Cross;
            KeyPreview = true;
            SelectedRect = Rectangle.Empty;
        }

        private Point ClampPoint(Point p) {
            int x = Math.Max(0, Math.Min(_bounds.Width, p.X));
            int y = Math.Max(0, Math.Min(_bounds.Height, p.Y));
            return new Point(x, y);
        }

        protected override void OnShown(EventArgs e) {
            base.OnShown(e);
            SetWindowPos(Handle, HwndTopMost, _bounds.Left, _bounds.Top, _bounds.Width, _bounds.Height, SwpShowWindow);
            Activate();
        }

        protected override void OnPaintBackground(PaintEventArgs e) {
        }

        protected override void OnPaint(PaintEventArgs e) {
            e.Graphics.DrawImage(_dim, _fullRect, _fullRect, GraphicsUnit.Pixel);
            if (SelectedRect.Width > 0 && SelectedRect.Height > 0) {
                e.Graphics.DrawImage(_full, SelectedRect, SelectedRect, GraphicsUnit.Pixel);
                e.Graphics.DrawRectangle(_pen, SelectedRect);
                string txt = SelectedRect.Width + " x " + SelectedRect.Height + " (Esc \u53d6\u6d88)";
                SizeF sz = e.Graphics.MeasureString(txt, _labelFont);
                int tx = SelectedRect.X;
                int ty = Math.Max(4, SelectedRect.Y - (int)sz.Height - 8);
                e.Graphics.FillRectangle(_labelBg, tx, ty, (int)sz.Width + 10, (int)sz.Height + 4);
                e.Graphics.DrawString(txt, _labelFont, _labelFg, tx + 5, ty + 2);
            }
        }

        protected override void OnKeyDown(KeyEventArgs e) {
            if (e.KeyCode == Keys.Escape) {
                Confirmed = false;
                Close();
                return;
            }
            base.OnKeyDown(e);
        }

        protected override void OnMouseDown(MouseEventArgs e) {
            if (e.Button == MouseButtons.Right) {
                Confirmed = false;
                Close();
                return;
            }
            if (e.Button == MouseButtons.Left) {
                _dragging = true;
                _startPt = ClampPoint(e.Location);
                SelectedRect = Rectangle.Empty;
            }
            base.OnMouseDown(e);
        }

        protected override void OnMouseMove(MouseEventArgs e) {
            if (!_dragging) {
                base.OnMouseMove(e);
                return;
            }
            Point cur = ClampPoint(e.Location);
            int x = Math.Min(_startPt.X, cur.X);
            int y = Math.Min(_startPt.Y, cur.Y);
            int w = Math.Abs(cur.X - _startPt.X);
            int h = Math.Abs(cur.Y - _startPt.Y);
            SelectedRect = new Rectangle(x, y, w, h);
            Invalidate();
            base.OnMouseMove(e);
        }

        protected override void OnMouseUp(MouseEventArgs e) {
            if (!_dragging) {
                base.OnMouseUp(e);
                return;
            }
            _dragging = false;
            if (SelectedRect.Width >= 4 && SelectedRect.Height >= 4) {
                Confirmed = true;
            }
            Close();
            base.OnMouseUp(e);
        }

        protected override void Dispose(bool disposing) {
            if (disposing) {
                _pen.Dispose();
                _labelFont.Dispose();
                _labelBg.Dispose();
                _labelFg.Dispose();
            }
            base.Dispose(disposing);
        }
    }

    [STAThread]
    private static int Main(string[] args) {
        try {
            if (args.Length < 2) return 2;
            string mode = args[0];
            string outPath = args[1];
            if (string.IsNullOrEmpty(outPath)) return 2;

            EnablePerMonitorDpiV2();
            Rectangle bounds = SystemInformation.VirtualScreen;
            if (bounds.Width <= 0 || bounds.Height <= 0) return 3;

            Rectangle fullRect = new Rectangle(0, 0, bounds.Width, bounds.Height);
            using (Bitmap full = new Bitmap(bounds.Width, bounds.Height, PixelFormat.Format32bppArgb)) {
                using (Graphics fg = Graphics.FromImage(full)) {
                    fg.CopyFromScreen(bounds.Left, bounds.Top, 0, 0, bounds.Size, CopyPixelOperation.SourceCopy);
                }
                if (string.Equals(mode, "fullscreen", StringComparison.OrdinalIgnoreCase)) {
                    SaveCapture(full, outPath);
                    Console.Out.Write(bounds.Width + "x" + bounds.Height);
                    return 0;
                }
                if (!string.Equals(mode, "region", StringComparison.OrdinalIgnoreCase)) {
                    return 2;
                }
                using (Bitmap dim = new Bitmap(bounds.Width, bounds.Height, PixelFormat.Format32bppArgb)) {
                    using (Graphics dg = Graphics.FromImage(dim)) {
                        dg.DrawImage(full, fullRect, fullRect, GraphicsUnit.Pixel);
                        using (SolidBrush shade = new SolidBrush(Color.FromArgb(110, 0, 0, 0))) {
                            dg.FillRectangle(shade, fullRect);
                        }
                    }
                    Application.EnableVisualStyles();
                    using (CaptureOverlayForm form = new CaptureOverlayForm(full, dim, bounds)) {
                        form.ShowDialog();
                        if (form.Confirmed && form.SelectedRect.Width >= 4 && form.SelectedRect.Height >= 4) {
                            Rectangle r = Rectangle.Intersect(form.SelectedRect, fullRect);
                            if (r.Width >= 4 && r.Height >= 4) {
                                using (Bitmap crop = new Bitmap(r.Width, r.Height, PixelFormat.Format32bppArgb)) {
                                    using (Graphics cg = Graphics.FromImage(crop)) {
                                        cg.DrawImage(full, new Rectangle(0, 0, r.Width, r.Height), r, GraphicsUnit.Pixel);
                                    }
                                    SaveCapture(crop, outPath);
                                    Console.Out.Write(r.Width + "x" + r.Height);
                                }
                            }
                        }
                    }
                }
            }
            return 0;
        } catch (Exception ex) {
            Console.Error.WriteLine(ex.Message);
            return 1;
        }
    }
}
"#;

pub(super) fn find_csc_exe() -> Option<&'static Path> {
    const CANDIDATES: &[&str] = &[
        r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
        r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
    ];
    CANDIDATES.iter().map(Path::new).find(|p| p.is_file())
}

pub(super) fn default_helper_cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(
            || std::env::temp_dir().join("axon-soma-helpers"),
            |base| base.join("AxonSoma").join("helpers"),
        )
}

pub(super) fn ensure_default_capture_helper_exe() -> Option<PathBuf> {
    ensure_capture_helper_exe(&default_helper_cache_dir())
}

pub(super) fn ensure_capture_helper_exe(cache_dir: &Path) -> Option<PathBuf> {
    let helper_path = cache_dir.join(CAPTURE_HELPER_EXE_NAME);
    if helper_path.is_file() {
        return Some(helper_path);
    }
    let _guard = COMPILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if helper_path.is_file() {
        return Some(helper_path);
    }
    let csc = find_csc_exe()?;
    std::fs::create_dir_all(cache_dir).ok()?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let cs_path = cache_dir.join(format!("axon-soma-screenshot-helper-{pid}-{stamp}.cs"));
    let tmp_exe = cache_dir.join(format!("axon-soma-screenshot-helper-{pid}-{stamp}.tmp.exe"));
    if std::fs::write(&cs_path, WINDOWS_CAPTURE_HELPER_CS).is_err() {
        let _ = std::fs::remove_file(&cs_path);
        return None;
    }
    let out_arg = format!("/out:{}", tmp_exe.display());
    let status = Command::new(csc)
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "/nologo",
            "/optimize+",
            "/target:exe",
            "/reference:System.Windows.Forms.dll",
            "/reference:System.Drawing.dll",
        ])
        .arg(&out_arg)
        .arg(&cs_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_file(&cs_path);
    if !matches!(status, Ok(s) if s.success()) || !tmp_exe.is_file() {
        let _ = std::fs::remove_file(&tmp_exe);
        return None;
    }
    if std::fs::rename(&tmp_exe, &helper_path).is_err() {
        let _ = std::fs::remove_file(&tmp_exe);
        return helper_path.is_file().then_some(helper_path);
    }
    Some(helper_path)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn windows_capture_helper_contract_and_live_fullscreen() {
        assert!(WINDOWS_CAPTURE_HELPER_CS.contains("SetProcessDpiAwarenessContext"));
        assert!(WINDOWS_CAPTURE_HELPER_CS.contains("AutoScaleMode.None"));
        assert!(WINDOWS_CAPTURE_HELPER_CS.contains("GraphicsUnit.Pixel"));
        assert!(WINDOWS_CAPTURE_HELPER_CS.contains("SetWindowPos"));
        assert!(!WINDOWS_CAPTURE_HELPER_CS.contains("BackgroundImage"));

        if find_csc_exe().is_none() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = ensure_capture_helper_exe(dir.path()).expect("compile capture helper exe");
        let out_path = dir.path().join("fullscreen-capture.img");
        let out = Command::new(&helper)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["fullscreen"])
            .arg(&out_path)
            .output()
            .expect("run capture helper");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "capture helper failed (exit {:?}): {stderr}",
            out.status.code()
        );
        let dims = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (w, h) = dims
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            .expect("stdout must be WxH");
        assert!(w > 0 && h > 0, "expected positive dimensions, got {dims}");

        let bytes = std::fs::read(&out_path).expect("read captured image");
        assert!(!bytes.is_empty(), "captured image must not be empty");
        assert!(
            bytes.len() <= axon_protocol::MAX_INLINE_IMAGE_BYTES,
            "captured image exceeds 8 MiB limit: {}",
            bytes.len()
        );
        let is_png = bytes.starts_with(&[0x89, b'P', b'N', b'G']);
        let is_jpeg = bytes.starts_with(&[0xFF, 0xD8, 0xFF]);
        assert!(is_png || is_jpeg, "captured image must be PNG or JPEG");
        eprintln!(
            "live capture ok: dims={dims} bytes={} format={}",
            bytes.len(),
            if is_jpeg { "jpeg" } else { "png" }
        );
    }
}
