use std::path::{Path, PathBuf};

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NativeCommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn cmd(
    program: impl Into<PathBuf>,
    args: impl IntoIterator<Item = impl Into<String>>,
) -> NativeCommandSpec {
    NativeCommandSpec {
        program: program.into(),
        args: args.into_iter().map(Into::into).collect(),
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn escape_applescript_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn build_macos_pick_folder_cmd(initial_dir: Option<&str>) -> NativeCommandSpec {
    let script = match initial_dir.map(str::trim).filter(|d| !d.is_empty()) {
        Some(dir) => format!(
            r#"POSIX path of (choose folder default location (POSIX file "{}"))"#,
            escape_applescript_string(dir)
        ),
        None => "POSIX path of (choose folder)".into(),
    };
    cmd("osascript", ["-e", &script])
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn build_macos_notify_cmd(title: &str, body: &str) -> NativeCommandSpec {
    let body = escape_applescript_string(body);
    let title = escape_applescript_string(title);
    let script = format!(r#"display notification "{body}" with title "{title}""#);
    cmd("osascript", ["-e", &script])
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn build_macos_screencapture_cmd(mode: &str, out_path: &Path) -> NativeCommandSpec {
    let out = out_path.to_string_lossy();
    let args: Vec<&str> = if mode == "fullscreen" {
        vec!["-x", &out]
    } else {
        vec!["-i", "-x", &out]
    };
    cmd("screencapture", args)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn build_macos_reveal_cmd(target: &Path, is_file: bool) -> NativeCommandSpec {
    let p = target.to_string_lossy();
    let args: Vec<&str> = if is_file { vec!["-R", &p] } else { vec![&p] };
    cmd("open", args)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn build_linux_pick_folder_cmd<F: FnMut(&str) -> Option<PathBuf>>(
    initial_dir: Option<&str>,
    mut probe: F,
) -> Option<NativeCommandSpec> {
    let clean = initial_dir.map(str::trim).filter(|d| !d.is_empty());
    if let Some(bin) = probe("zenity") {
        let mut args = vec!["--file-selection".to_string(), "--directory".to_string()];
        if let Some(d) = clean {
            args.push(format!("--filename={}/", d.trim_end_matches('/')));
        }
        return Some(cmd(bin, args));
    }
    probe("kdialog").map(|bin| {
        let mut args = vec!["--getexistingdirectory".to_string()];
        args.extend(clean.map(str::to_string));
        cmd(bin, args)
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn build_linux_screenshot_cmd<F: FnMut(&str) -> Option<PathBuf>>(
    mode: &str,
    out_path: &Path,
    mut probe: F,
) -> Option<NativeCommandSpec> {
    let out = out_path.to_string_lossy();
    let full = mode == "fullscreen";
    if let Some(bin) = probe("gnome-screenshot") {
        let args: Vec<&str> = if full {
            vec!["-f", &out]
        } else {
            vec!["-f", &out, "-a"]
        };
        return Some(cmd(bin, args));
    }
    if let Some(bin) = probe("spectacle") {
        return Some(cmd(
            bin,
            ["-b", "-n", "-o", &out, if full { "-f" } else { "-r" }],
        ));
    }
    full.then(|| probe("grim"))
        .flatten()
        .map(|bin| cmd(bin, [out.as_ref()]))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn build_linux_notify_cmd(title: &str, body: &str) -> NativeCommandSpec {
    cmd("notify-send", ["--", title, body])
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn build_linux_reveal_cmd(target: &Path, is_file: bool) -> NativeCommandSpec {
    let open = if is_file {
        target.parent().unwrap_or(target)
    } else {
        target
    };
    cmd("xdg-open", [open.to_string_lossy().as_ref()])
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub(super) fn parse_png_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 24 || bytes[..8] != SIG || &bytes[12..16] != b"IHDR" {
        return (None, None);
    }
    if u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) < 13 {
        return (None, None);
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (Some(w), Some(h))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod imp {
    use super::super::os_dialogs::{
        CaptureScreenshotResponse, MAX_CAPTURE_PNG_BYTES, NotifyResponse, PickFolderResponse,
    };
    use super::*;
    use std::io::ErrorKind;
    use std::process::Command;

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(in crate::server::native_desktop) fn find_in_path(name: &str) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let paths = std::env::var_os("PATH")?;
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|c| {
                std::fs::metadata(c)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
    }

    fn err_text(stderr: &[u8]) -> String {
        String::from_utf8_lossy(stderr).trim().to_string()
    }

    fn run_ok(s: &NativeCommandSpec) -> Result<String, (bool, String, Option<i32>)> {
        match Command::new(&s.program).args(&s.args).output() {
            Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout)
                .trim_end_matches(['\r', '\n'])
                .into()),
            Ok(o) => Err((true, err_text(&o.stderr), o.status.code())),
            Err(e) => Err((e.kind() != ErrorKind::NotFound, e.to_string(), None)),
        }
    }

    pub(in crate::server::native_desktop) fn pick_folder_unix(
        initial_dir: Option<String>,
    ) -> PickFolderResponse {
        let mut r = PickFolderResponse::default();
        #[cfg(target_os = "macos")]
        let s = build_macos_pick_folder_cmd(initial_dir.as_deref());
        #[cfg(target_os = "linux")]
        let Some(s) = build_linux_pick_folder_cmd(initial_dir.as_deref(), find_in_path) else {
            r.error = Some("no folder picker tool found (install zenity or kdialog)".into());
            return r;
        };
        match run_ok(&s) {
            Ok(p) => {
                (r.ok, r.supported, r.cancelled) = (true, true, p.is_empty());
                r.path = (!p.is_empty()).then_some(p);
            }
            Err((sup, err, code)) => {
                let cancel = sup
                    && if cfg!(target_os = "macos") {
                        err.contains("User canceled") || err.contains("-128")
                    } else {
                        code == Some(1) && err.is_empty()
                    };
                r.supported = sup;
                if cancel {
                    (r.ok, r.cancelled) = (true, true);
                } else {
                    r.error = Some(err);
                }
            }
        }
        r
    }

    pub(in crate::server::native_desktop) fn capture_screenshot_unix(
        mode: &str,
    ) -> CaptureScreenshotResponse {
        static CAPTURE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut r = CaptureScreenshotResponse::default();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let seq = CAPTURE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let out_path = std::env::temp_dir().join(format!(
            "soma-capture-{}-{ts}-{seq}.png",
            std::process::id()
        ));
        #[cfg(target_os = "macos")]
        let s = build_macos_screencapture_cmd(mode, &out_path);
        #[cfg(target_os = "linux")]
        let Some(s) = build_linux_screenshot_cmd(mode, &out_path, find_in_path) else {
            r.error = Some(
                "no screenshot tool found (install gnome-screenshot, spectacle, or grim)".into(),
            );
            return r;
        };
        let output = run_ok(&s);
        if let Err((sup, err, _)) = output {
            let _ = std::fs::remove_file(&out_path);
            (r.supported, r.error) = (sup, Some(err));
            return r;
        }
        r.supported = true;
        let meta = match std::fs::metadata(&out_path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                (r.ok, r.cancelled) = (true, true);
                return r;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                r.error = Some(format!("failed to inspect captured screenshot: {e}"));
                return r;
            }
        };
        if meta.len() == 0 {
            let _ = std::fs::remove_file(&out_path);
            (r.ok, r.cancelled) = (true, true);
            return r;
        }
        if meta.len() > MAX_CAPTURE_PNG_BYTES as u64 {
            let _ = std::fs::remove_file(&out_path);
            r.error = Some("captured screenshot exceeds 16 MiB limit".into());
            return r;
        }
        let raw = std::fs::read(&out_path);
        let _ = std::fs::remove_file(&out_path);
        let png = match raw {
            Ok(b) if b.is_empty() => {
                (r.ok, r.cancelled) = (true, true);
                return r;
            }
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                (r.ok, r.cancelled) = (true, true);
                return r;
            }
            Err(e) => {
                r.error = Some(format!("failed to read captured screenshot: {e}"));
                return r;
            }
        };
        if png.len() > MAX_CAPTURE_PNG_BYTES {
            r.error = Some("captured screenshot exceeds 16 MiB limit".into());
            return r;
        }
        let (w, h) = parse_png_dimensions(&png);
        (r.ok, r.media_type, r.filename) = (
            true,
            Some("image/png".into()),
            Some(format!("screenshot-{ts}.png")),
        );
        (r.width, r.height, r.data_base64) = (w, h, Some(axon_protocol::base64_encode(&png)));
        r
    }

    pub(in crate::server::native_desktop) fn notify_unix(
        title: String,
        body: String,
        tag: Option<String>,
    ) -> NotifyResponse {
        let mut r = NotifyResponse {
            tag,
            ..Default::default()
        };
        #[cfg(target_os = "macos")]
        let s = build_macos_notify_cmd(&title, &body);
        #[cfg(target_os = "linux")]
        let s = build_linux_notify_cmd(&title, &body);
        match run_ok(&s) {
            Ok(_) => (r.ok, r.dispatched, r.supported) = (true, true, true),
            Err((sup, err, _)) => (r.supported, r.error) = (sup, Some(err)),
        }
        r
    }

    pub(in crate::server::native_desktop) fn reveal_path_unix(
        target: &Path,
        _display: String,
    ) -> (bool, bool, bool, Option<String>) {
        #[cfg(target_os = "macos")]
        let s = build_macos_reveal_cmd(target, target.is_file());
        #[cfg(target_os = "linux")]
        let s = build_linux_reveal_cmd(target, target.is_file());
        match Command::new(&s.program).args(&s.args).spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                (true, true, true, None)
            }
            Err(e) => (
                false,
                false,
                e.kind() != ErrorKind::NotFound,
                Some(e.to_string()),
            ),
        }
    }
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), target_os = "linux"))]
#[allow(unused_imports)]
pub(super) use imp::find_in_path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) use imp::{capture_screenshot_unix, notify_unix, pick_folder_unix, reveal_path_unix};

#[cfg(test)]
mod tests {
    use super::*;

    fn only(want: &'static str) -> impl FnMut(&str) -> Option<PathBuf> {
        move |b| (b == want).then(|| PathBuf::from(format!("/usr/bin/{b}")))
    }

    #[test]
    fn escape_applescript_escapes_special_chars() {
        assert_eq!(escape_applescript_string("a\\b\"c\rd\ne"), r#"a\\b\"c d e"#);
    }

    #[test]
    fn macos_command_builders() {
        let p0 = build_macos_pick_folder_cmd(None);
        assert_eq!(p0.program, PathBuf::from("osascript"));
        assert_eq!(p0.args, ["-e", "POSIX path of (choose folder)"]);
        let p1 = build_macos_pick_folder_cmd(Some("/tmp/a\"b"));
        let e1 = r#"POSIX path of (choose folder default location (POSIX file "/tmp/a\"b"))"#;
        assert_eq!(p1.args[1], e1);
        let n = build_macos_notify_cmd("Hi\nAll", "Say \"ok\"\\now");
        let en = r#"display notification "Say \"ok\"\\now" with title "Hi All""#;
        assert_eq!(n.args[1], en);
        let (png, f, d) = (Path::new("/s.png"), Path::new("/a.txt"), Path::new("/d"));
        let sc = build_macos_screencapture_cmd;
        assert_eq!(sc("region", png).args, ["-i", "-x", "/s.png"]);
        assert_eq!(sc("fullscreen", png).args, ["-x", "/s.png"]);
        assert_eq!(build_macos_reveal_cmd(f, true).args, ["-R", "/a.txt"]);
        assert_eq!(build_macos_reveal_cmd(d, false).args, ["/d"]);
    }

    #[test]
    fn linux_command_builders_and_fallbacks() {
        let z = build_linux_pick_folder_cmd(Some("/u/p/"), only("zenity")).unwrap();
        assert_eq!(
            z.args,
            ["--file-selection", "--directory", "--filename=/u/p/"]
        );
        let k = build_linux_pick_folder_cmd(Some("/u"), only("kdialog")).unwrap();
        assert_eq!(k.args, ["--getexistingdirectory", "/u"]);
        assert!(build_linux_pick_folder_cmd(None, |_| None).is_none());
        let o = Path::new("/c.png");
        let g = build_linux_screenshot_cmd("region", o, only("gnome-screenshot")).unwrap();
        assert_eq!(g.args, ["-f", "/c.png", "-a"]);
        let s = build_linux_screenshot_cmd("fullscreen", o, only("spectacle")).unwrap();
        assert_eq!(s.args, ["-b", "-n", "-o", "/c.png", "-f"]);
        assert!(build_linux_screenshot_cmd("region", o, only("grim")).is_none());
        assert_eq!(
            build_linux_screenshot_cmd("fullscreen", o, only("grim"))
                .unwrap()
                .args,
            ["/c.png"]
        );
        assert!(build_linux_screenshot_cmd("fullscreen", o, |_| None).is_none());
        let nt = build_linux_notify_cmd("--urgency=critical", "-t");
        assert_eq!(nt.args, ["--", "--urgency=critical", "-t"]);
        let (rv, f, d) = (
            build_linux_reveal_cmd,
            Path::new("/a/b.rs"),
            Path::new("/a"),
        );
        assert_eq!(rv(f, true).args, ["/a"]);
        assert_eq!(rv(d, false).args, ["/a"]);
    }

    #[test]
    fn parse_png_dimensions_validates_signature_and_ihdr() {
        let mut h = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        h.extend_from_slice(&13u32.to_be_bytes());
        h.extend_from_slice(b"IHDR");
        h.extend_from_slice(&1920u32.to_be_bytes());
        h.extend_from_slice(&1080u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&h), (Some(1920), Some(1080)));
        assert_eq!(parse_png_dimensions(&h[..16]), (None, None));
        let mut bad = h.clone();
        bad[0] = 0;
        assert_eq!(parse_png_dimensions(&bad), (None, None));
        h[11] = 12;
        assert_eq!(parse_png_dimensions(&h), (None, None));
    }
}
