//! Copies `WebView2Loader.dll` next to the built `soma-desktop.exe` on `windows-gnu`.
//!
//! `webview2-com-sys` links `WebView2LoaderStatic.lib` only on `target_env = "msvc"`; on
//! `windows-gnu` it dynamically links `WebView2Loader.dll`, which must sit beside the binary.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    copy_webview2_loader_for_gnu();
}

#[cfg(windows)]
fn copy_webview2_loader_for_gnu() {
    use std::path::{Path, PathBuf};

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu")
        || std::env::var_os("CARGO_FEATURE_NATIVE_WEBVIEW").is_none()
    {
        return;
    }

    let arch_dir = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") | Ok("arm64ec") => "x64",
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => return,
    };

    let Some(out_dir) = std::env::var_os("OUT_DIR").map(PathBuf::from) else {
        return;
    };
    // OUT_DIR = <target>/<profile>/build/<pkg>-<hash>/out
    let Some(build_dir) = out_dir.ancestors().nth(2) else {
        return;
    };
    let Some(profile_dir) = out_dir.ancestors().nth(3) else {
        return;
    };

    let Some(src) = find_latest_loader(build_dir, arch_dir) else {
        println!(
            "cargo:warning=WebView2Loader.dll ({arch_dir}) not found under {}",
            build_dir.display()
        );
        return;
    };

    let dest = profile_dir.join("WebView2Loader.dll");
    let up_to_date = match (std::fs::read(&src), std::fs::read(&dest)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !up_to_date {
        let _ = std::fs::copy(&src, &dest);
    }

    fn find_latest_loader(build_dir: &Path, arch_dir: &str) -> Option<PathBuf> {
        let entries = std::fs::read_dir(build_dir).ok()?;
        let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("webview2-com-sys-") {
                continue;
            }
            let candidate = entry
                .path()
                .join("out")
                .join(arch_dir)
                .join("WebView2Loader.dll");
            let Ok(meta) = std::fs::metadata(&candidate) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
                best = Some((mtime, candidate));
            }
        }
        best.map(|(_, path)| path)
    }
}
