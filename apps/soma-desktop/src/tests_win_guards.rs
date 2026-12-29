use super::*;

fn collect_prod_rs_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_prod_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "tests.rs" || name.starts_with("tests_") {
                continue;
            }
            out.push(path);
        }
    }
}

/// Returns only production lines before the first top-level `#[cfg(test)]` / `#[cfg(all(test,` block.
fn strip_cfg_test_tail(src: &str) -> Vec<(usize, &str)> {
    let mut lines = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("#[cfg(test)]") || trimmed.starts_with("#[cfg(all(test,") {
            break;
        }
        lines.push((idx + 1, line));
    }
    lines
}

fn has_command_new(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with("//") {
        return false;
    }
    trimmed.contains("Command::new(")
}

#[test]
fn windows_subprocess_static_guard_no_window_and_ansi_hygiene() {
    let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut rs_files = Vec::new();
    collect_prod_rs_files(&src_root, &mut rs_files);
    rs_files.sort();
    assert!(!rs_files.is_empty(), "expected production .rs files");

    // Explicitly allowlisted `Command::new(` sites with clear justification:
    // (rel_posix_suffix, snippet_needle, reason)
    let allowlist: &[(&str, &str, &str)] = &[
        (
            "launcher/mod.rs",
            "Command::new(&exe)",
            "Intentional Edge/Chrome GUI app window launch (GUI subsystem, no console)",
        ),
        (
            "launcher/native_webview.rs",
            "Command::new(\"open\")",
            "macOS-only browser launch (compiled out on Windows)",
        ),
        (
            "launcher/tui_spawner.rs",
            "Command::new(",
            "Intentional interactive terminal emulator / soma-tui launch",
        ),
        (
            "server/native_desktop/unix_dialogs.rs",
            "Command::new(",
            "macOS/Linux-only dialog & screenshot helper (compiled out on Windows)",
        ),
        (
            "server/native_desktop/workspace_tree.rs",
            "Command::new(\"explorer.exe\")",
            "Intentional Windows Explorer GUI file manager launch",
        ),
        (
            "server/secret_vault/linux_secret.rs",
            "Command::new(\"secret-tool\")",
            "Linux-only Secret Service helper (compiled out on Windows)",
        ),
        (
            "server/secret_vault/macos_keychain.rs",
            "Command::new(SECURITY_BIN)",
            "macOS-only Keychain helper (compiled out on Windows)",
        ),
        (
            "supervisor.rs",
            "Command::new(\"pgrep\")",
            "Unix-only process-tree lookup (compiled out on Windows)",
        ),
        (
            "supervisor.rs",
            "Command::new(\"kill\")",
            "Unix-only signal dispatch (compiled out on Windows)",
        ),
    ];

    let mut violations = Vec::new();
    let mut verified_sites = 0usize;

    for file in &rs_files {
        let rel = file
            .strip_prefix(&src_root)
            .expect("strip src root")
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(file).expect("read prod rs");
        let prod_lines = strip_cfg_test_tail(&text);

        for (i, (lineno, line)) in prod_lines.iter().enumerate() {
            if !has_command_new(line) {
                continue;
            }
            if allowlist
                .iter()
                .any(|(suffix, needle, _)| rel.ends_with(suffix) && line.contains(needle))
            {
                continue;
            }

            let window_end = (i + 30).min(prod_lines.len());
            let snippet: String = prod_lines[i..window_end]
                .iter()
                .map(|(_, l)| *l)
                .collect::<Vec<_>>()
                .join("\n");

            if !snippet.contains("creation_flags(CREATE_NO_WINDOW)")
                && !snippet.contains("creation_flags(0x0800_0000)")
                && !snippet.contains("creation_flags(super::win_capture_cs::CREATE_NO_WINDOW)")
            {
                violations.push(format!(
                    "{rel}:{lineno}: missing creation_flags(CREATE_NO_WINDOW) for `{}`",
                    line.trim()
                ));
            }
            verified_sites += 1;
        }
    }

    assert!(
        verified_sites >= 10,
        "expected >= 10 guarded Windows subprocess sites, found {verified_sites}"
    );
    assert!(
        violations.is_empty(),
        "Windows subprocess CREATE_NO_WINDOW violations:\n{}",
        violations.join("\n")
    );

    // Verify every stderr-to-UI site in os_dialogs.rs strips ANSI escapes and sets NO_COLOR=1.
    let os_dialogs = std::fs::read_to_string(src_root.join("server/native_desktop/os_dialogs.rs"))
        .expect("read os_dialogs.rs");
    let raw_stderr_count = os_dialogs
        .matches("String::from_utf8_lossy(&o.stderr)")
        .count()
        + os_dialogs
            .matches("String::from_utf8_lossy(&out.stderr)")
            .count();
    let stripped_stderr_count = os_dialogs
        .matches("strip_ansi_escapes(&String::from_utf8_lossy(&o.stderr))")
        .count()
        + os_dialogs
            .matches("strip_ansi_escapes(&String::from_utf8_lossy(&out.stderr))")
            .count();
    assert!(raw_stderr_count >= 3, "expected >= 3 Windows stderr sites");
    assert_eq!(
        raw_stderr_count, stripped_stderr_count,
        "every stderr-to-UI site in os_dialogs.rs must call strip_ansi_escapes"
    );
    let no_color_count = os_dialogs.matches(".env(\"NO_COLOR\", \"1\")").count();
    assert!(
        no_color_count >= 4,
        "expected NO_COLOR=1 on all 4 Windows subprocess launches in os_dialogs.rs, got {no_color_count}"
    );
}

#[tokio::test]
async fn pathological_path_matrix_workspace_tree_git_and_reveal() {
    let tmp = TempDir::new().expect("tempdir");
    let tricky_dir = tmp.path().join("测试工作区 空格 project");
    let nested_dir = tricky_dir.join("子目录 with space");
    std::fs::create_dir_all(&nested_dir).expect("create nested dir");
    std::fs::write(nested_dir.join("hello 中文.txt"), "ok\n").expect("write test file");

    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start desktop server");
    let addr = handle.addr();

    // 1. Add workspace with spaces & Chinese characters.
    let (st, _, ws_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/workspace",
        Some(serde_json::json!({ "workspace_root": tricky_dir.to_string_lossy() })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "set workspace Chinese+space failed");
    let ws_body = String::from_utf8_lossy(&ws_bytes);
    assert!(!ws_body.contains("E_INVALIDARG"));

    // 2. Tree root, nested subpath with spaces & Chinese, and forward-slash separator.
    let (st, _, tree_bytes) = send_http(addr, Method::GET, "/desktop/workspace-tree", None).await;
    assert_eq!(st, StatusCode::OK);
    let tree_json: serde_json::Value = serde_json::from_slice(&tree_bytes).expect("parse tree");
    assert_eq!(tree_json["ok"], true);
    assert!(
        tree_json["entries"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["name"] == "子目录 with space"))
    );
    let tree_root_str = tree_json["workspace_root"].as_str().unwrap_or("");
    assert!(
        !tree_root_str.starts_with(r"\\?\"),
        "display workspace_root must strip verbatim prefix: {tree_root_str}"
    );

    let encoded_sub: String =
        url::form_urlencoded::byte_serialize("子目录 with space".as_bytes()).collect();
    let (st, _, sub_bytes) = send_http(
        addr,
        Method::GET,
        &format!("/desktop/workspace-tree?dir={encoded_sub}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let sub_json: serde_json::Value = serde_json::from_slice(&sub_bytes).expect("parse sub tree");
    assert!(
        sub_json["entries"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["name"] == "hello 中文.txt"))
    );

    // 3. Reveal path (dry_run) with nested forward-slash Chinese+space path under \\?\ canon root.
    let (st, _, rev_bytes) = send_http(
        addr,
        Method::POST,
        "/desktop/reveal-path",
        Some(serde_json::json!({
            "rel_path": "子目录 with space/hello 中文.txt",
            "dry_run": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "reveal nested file failed");
    let rev_json: serde_json::Value = serde_json::from_slice(&rev_bytes).expect("parse reveal");
    assert_eq!(rev_json["ok"], true);
    let rev_path = rev_json["path"].as_str().unwrap_or("");
    assert!(!rev_path.starts_with(r"\\?\"));
    assert!(!rev_path.contains("E_INVALIDARG"));

    // 4. Git info on non-git Chinese+space directory.
    let (st, _, git_bytes) =
        send_http(addr, Method::GET, "/desktop/workspace-git-info", None).await;
    assert_eq!(st, StatusCode::OK);
    let git_json: serde_json::Value = serde_json::from_slice(&git_bytes).expect("parse git info");
    assert_eq!(git_json["ok"], true);
    assert_eq!(git_json["is_git"], false);
    assert!(
        !git_json["workspace_root"]
            .as_str()
            .unwrap_or("")
            .starts_with(r"\\?\")
    );

    // 5. Reject verbatim absolute path & traversal cleanly (no panic, no E_INVALIDARG).
    for bad_rel in [
        r"\\?\C:\Windows\System32",
        r"\\?\UNC\server\share\x",
        "../../etc/passwd",
        "does-not-exist/测试",
    ] {
        let (st, _, err_bytes) = send_http(
            addr,
            Method::POST,
            "/desktop/reveal-path",
            Some(serde_json::json!({ "rel_path": bad_rel, "dry_run": true })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for {bad_rel}");
        let err_str = String::from_utf8_lossy(&err_bytes);
        assert!(
            !err_str.contains("E_INVALIDARG"),
            "unexpected E_INVALIDARG for {bad_rel}: {err_str}"
        );
    }

    // 6. Extended-length verbatim prefix \\?\ when setting workspace root (Windows).
    #[cfg(target_os = "windows")]
    {
        let verbatim_ws = format!(r"\\?\{}", tricky_dir.display());
        let (st, _, v_bytes) = send_http(
            addr,
            Method::POST,
            "/v1/workspace",
            Some(serde_json::json!({ "workspace_root": verbatim_ws })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "set verbatim workspace failed");
        assert!(!String::from_utf8_lossy(&v_bytes).contains("E_INVALIDARG"));

        let (st, _, git_bytes) =
            send_http(addr, Method::GET, "/desktop/workspace-git-info", None).await;
        assert_eq!(st, StatusCode::OK);
        let git_json: serde_json::Value =
            serde_json::from_slice(&git_bytes).expect("parse verbatim git");
        assert_eq!(git_json["ok"], true);
        assert_eq!(git_json["is_git"], false);

        // AppWindowSpec must strip \\?\ and \\?\UNC\ prefixes.
        let spec = AppWindowSpec {
            url: "http://127.0.0.1:4780".to_string(),
            profile_dir: PathBuf::from(r"\\?\unc\server\share\测试 profile"),
            width: 1280,
            height: 800,
        };
        let args = spec.build_args();
        let uda = args
            .iter()
            .find(|a| a.starts_with("--user-data-dir="))
            .expect("user-data-dir arg");
        assert_eq!(uda, r"--user-data-dir=\\server\share\测试 profile");
    }

    // 7. Non-existent workspace root returns structured error (never panic, never E_INVALIDARG).
    let missing_ws = tmp.path().join("does_not_exist_测试 空格");
    let (st, _, m_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/workspace",
        Some(serde_json::json!({ "workspace_root": missing_ws.to_string_lossy() })),
    )
    .await;
    assert!(
        st.is_client_error() || st.is_server_error(),
        "expected error for missing workspace, got {st}"
    );
    let m_text = String::from_utf8_lossy(&m_bytes);
    assert!(
        !m_text.contains("E_INVALIDARG"),
        "unexpected E_INVALIDARG: {m_text}"
    );

    // 8. Real Git repository under Chinese + space directory works via /desktop/workspace-git-info.
    let git_ws = tmp.path().join("git 测试仓库 空格");
    std::fs::create_dir_all(&git_ws).expect("create git_ws");
    let mut git_init = std::process::Command::new("git");
    git_init.args(["init", "-q"]).current_dir(&git_ws);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        git_init.creation_flags(0x0800_0000);
    }
    if git_init.status().is_ok_and(|s| s.success()) {
        std::fs::write(git_ws.join("测试文件.txt"), "hello\n").expect("write untracked");
        let (st, _, _) = send_http(
            addr,
            Method::POST,
            "/v1/workspace",
            Some(serde_json::json!({ "workspace_root": git_ws.to_string_lossy() })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _, g_bytes) =
            send_http(addr, Method::GET, "/desktop/workspace-git-info", None).await;
        assert_eq!(st, StatusCode::OK);
        let g_json: serde_json::Value = serde_json::from_slice(&g_bytes).expect("parse git");
        assert_eq!(g_json["ok"], true);
        assert_eq!(g_json["is_git"], true);
        assert_eq!(g_json["untracked_count"], 1);
        assert_eq!(g_json["changed_count"], 1);
    }

    handle.shutdown();
}

#[cfg(target_os = "windows")]
#[test]
fn embedded_powershell_scripts_parse_cleanly() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root");
    let script = repo_root.join("scripts/check_win_ps_scripts.py");
    assert!(script.is_file(), "missing {}", script.display());

    let out = std::process::Command::new("python")
        .args(["-I", "-B", "-X", "utf8"])
        .arg(&script)
        .arg("--skip-cs")
        .creation_flags(CREATE_NO_WINDOW)
        .env("NO_COLOR", "1")
        .output()
        .expect("run check_win_ps_scripts.py");
    assert!(
        out.status.success(),
        "check_win_ps_scripts.py failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("OK: 7 embedded PowerShell script(s)"),
        "unexpected validator output: {stdout}"
    );
}
