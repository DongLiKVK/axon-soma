use super::*;

#[tokio::test]
async fn extensions_endpoints_and_ui_markers_are_wired() {
    let tmp = TempDir::new().expect("tempdir");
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
    .expect("start server");
    let addr = handle.addr();

    let (st, _, html) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    let html_str = String::from_utf8_lossy(&html);
    assert!(html_str.contains("pane-extensions"));
    assert!(html_str.contains("extension-install-form"));

    let (st, _, api_js) = send_http(addr, Method::GET, "/api.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let api_js_str = String::from_utf8_lossy(&api_js);
    assert!(api_js_str.contains("listExtensions"));
    assert!(api_js_str.contains("restartExtension"));

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (st, _, js_bytes) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {path}");
        all_js.push_str(&String::from_utf8_lossy(&js_bytes));
        all_js.push('\n');
    }
    assert!(all_js.contains("applyExtensionThemeTokens"));
    assert!(all_js.contains("MCP 运行中"));
    assert!(all_js.contains("active_routing_hints"));

    let (st, _, list_bytes) = send_http(addr, Method::GET, "/v1/extensions", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_bytes).contains("\"contract_version\":1"));

    let install_req = serde_json::json!({
        "manifest": {
            "manifest_version": 1,
            "id": "ui-ext",
            "name": "UI Extension",
            "version": "1.0.0",
            "required_capabilities": ["skills.v1"]
        },
        "enable": true,
        "timestamp_ms": 100
    });
    let (st, _, inst_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/extensions/install",
        Some(install_req),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(String::from_utf8_lossy(&inst_bytes).contains("\"active\""));

    handle.shutdown();
}

#[tokio::test]
async fn v2_review_heartbeat_and_swarm_endpoints_and_ui_markers() {
    let tmp = TempDir::new().expect("tempdir");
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
    .expect("start server");
    let addr = handle.addr();

    let (st, _, html) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    let html_str = String::from_utf8_lossy(&html);
    assert!(html_str.contains("prefill-heartbeat-bar"));
    assert!(html_str.contains("diff-annotation-form"));
    assert!(html_str.contains("btn-feed-annotations"));
    assert!(html_str.contains("btn-pr-draft"));
    assert!(html_str.contains("swarm-workers-list"));

    let (st, _, api_js) = send_http(addr, Method::GET, "/api.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let api_js_str = String::from_utf8_lossy(&api_js);
    assert!(api_js_str.contains("feedAnnotations"));
    assert!(api_js_str.contains("getSwarmProjection"));
    assert!(api_js_str.contains("createPrDraft"));
    assert!(api_js_str.contains("applyWorktree"));
    assert!(api_js_str.contains("commitWorkspace"));

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (st, _, js_bytes) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {path}");
        all_js.push_str(&String::from_utf8_lossy(&js_bytes));
        all_js.push('\n');
    }
    assert!(all_js.contains("prefill_heartbeat"));
    assert!(all_js.contains("needs_human"));
    assert!(all_js.contains("stopped"));
    assert!(all_js.contains("Thinking..."));

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "review-1".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let add_req = serde_json::json!({
        "file_path": "src/lib.rs",
        "start_line": 10,
        "end_line": 12,
        "comment": "avoid unwrap here",
        "timestamp_ms": 101
    });
    let (st, _, add_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/review-1/annotations",
        Some(add_req),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let add_json: serde_json::Value = serde_json::from_slice(&add_bytes).expect("parse add ann");
    assert_eq!(add_json["file_path"], "src/lib.rs");

    let (st, _, list_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/review-1/annotations", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_bytes).contains("avoid unwrap here"));

    let feed_req = serde_json::json!({
        "dry_run": true,
        "stream": false,
        "clear_after_feed": false,
        "timestamp_ms": 102
    });
    let (st, _, feed_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/review-1/annotations/feed",
        Some(feed_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&feed_bytes).contains("prefix_sha256"));

    let (st, _, _) = send_http(
        addr,
        Method::DELETE,
        "/v1/sessions/review-1/annotations",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    handle.shutdown();
}

#[tokio::test]
async fn s14_harness_v3_parity_pure_dom_and_embedded_routes() {
    let tmp = TempDir::new().expect("tempdir");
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
    .expect("start server");
    let addr = handle.addr();

    let (st, _, html_bytes) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    let html_str = String::from_utf8_lossy(&html_bytes);

    let (st, _, api_bytes) = send_http(addr, Method::GET, "/api.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let api_str = String::from_utf8_lossy(&api_bytes);

    let mut js_sources = Vec::new();
    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (st, _, js_bytes) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {path}");
        let body = String::from_utf8_lossy(&js_bytes).into_owned();
        all_js.push_str(&body);
        all_js.push('\n');
        js_sources.push((*path, body));
    }

    // Strict pure-DOM invariant: ZERO innerHTML / outerHTML / insertAdjacentHTML / document.write across all UI assets.
    assert!(
        !html_str.contains("innerHTML"),
        "index.html must not contain innerHTML"
    );
    assert!(
        !html_str.contains("outerHTML"),
        "index.html must not contain outerHTML"
    );
    assert!(
        !html_str.contains("insertAdjacentHTML"),
        "index.html must not contain insertAdjacentHTML"
    );
    assert!(
        !html_str.contains("document.write"),
        "index.html must not contain document.write"
    );
    for (name, content) in &js_sources {
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(
                !content.contains(forbidden),
                "{name} must not contain {forbidden}"
            );
        }
    }

    // Verify all S14 UI markers across index.html, api.js, and app.js.
    for marker in [
        "pane-tokens",
        "usage-calls-list",
        "pane-checkpoints",
        "checkpoints-list",
        "btn-confirm-rewind",
        "fork-session-form",
        "pane-harness",
        "skills-list",
        "permission-rules-form",
        "bg-processes-list",
        "composer-attachment-input",
        "btn-composer-attach",
        "composer-attachments",
    ] {
        assert!(
            html_str.contains(marker),
            "index.html missing S14 marker: {marker}"
        );
    }

    for api_fn in [
        "getConfig",
        "saveConfig",
        "getPermissionRules",
        "savePermissionRules",
        "listSkills",
        "listCommands",
        "listAttachments",
        "uploadAttachment",
        "getAttachment",
        "getUsageCalls",
        "listCheckpoints",
        "rewindSession",
        "forkSession",
        "listBgProcesses",
        "stopBgProcess",
        "attachment_ids",
    ] {
        assert!(
            api_str.contains(api_fn),
            "api.js missing S14 wrapper: {api_fn}"
        );
    }

    for app_marker in [
        "RealProviderReceipt",
        "SimulatedMockServer",
        "EstimatedUnavailable",
        "refreshUsageCalls",
        "refreshCheckpoints",
        "refreshHarnessPanel",
        "uploadImageFile",
        "attachment_ids",
    ] {
        assert!(
            all_js.contains(app_marker),
            "split JS assets missing S14 marker: {app_marker}"
        );
    }

    // Embedded mode roundtrip for Phase 2 /v1/* routes.
    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "s14-demo".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, cfg_bytes) = send_http(addr, Method::GET, "/v1/config", None).await;
    assert_eq!(st, StatusCode::OK);
    let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_bytes).expect("parse config");
    assert!(cfg_json.get("config").is_some());
    assert!(cfg_json.get("source_report").is_some());
    assert!(cfg_json.get("sandbox_probe").is_some());

    let (st, _, rules_bytes) = send_http(addr, Method::GET, "/v1/permissions/rules", None).await;
    assert_eq!(st, StatusCode::OK);
    let rules_json: serde_json::Value = serde_json::from_slice(&rules_bytes).expect("parse rules");
    assert!(rules_json.get("allow_tools").is_some());

    let updated_rules = serde_json::json!({
        "allow_tools": ["read_file", "list_files"],
        "deny_tools": ["run_command"],
        "allow_command_prefixes": ["cargo test"],
        "deny_command_prefixes": ["rm -rf"],
        "allow_write_globs": ["src/**"],
        "deny_write_globs": [".env*"]
    });
    let (st, _, saved_rules_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/permissions/rules",
        Some(updated_rules),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let saved_rules: serde_json::Value =
        serde_json::from_slice(&saved_rules_bytes).expect("parse saved rules");
    assert_eq!(
        saved_rules["allow_tools"],
        serde_json::json!(["read_file", "list_files"])
    );

    let (st, _, skills_bytes) = send_http(addr, Method::GET, "/v1/skills", None).await;
    assert_eq!(st, StatusCode::OK);
    let skills_json: serde_json::Value =
        serde_json::from_slice(&skills_bytes).expect("parse skills");
    assert!(skills_json.is_array());

    let (st, _, usage_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/s14-demo/usage-calls", None).await;
    assert_eq!(st, StatusCode::OK);
    let usage_json: serde_json::Value =
        serde_json::from_slice(&usage_bytes).expect("parse usage-calls");
    assert_eq!(usage_json["session_id"], "s14-demo");
    assert!(usage_json["calls"].is_array());
    assert!(usage_json["breakdown"].is_object());

    let (st, _, cp_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/s14-demo/checkpoints", None).await;
    assert_eq!(st, StatusCode::OK);
    let cp_json: serde_json::Value = serde_json::from_slice(&cp_bytes).expect("parse checkpoints");
    assert!(cp_json.is_array());

    let (st, _, bg_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/s14-demo/bg-processes",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let bg_json: serde_json::Value = serde_json::from_slice(&bg_bytes).expect("parse bg-processes");
    assert!(bg_json.is_array());

    handle.shutdown();
}

#[tokio::test]
async fn desktop_permission_is_applied_at_creation_only() {
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_desktop_server(
        DesktopBackend::Embedded(open_temp_bridge(&tmp)),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start embedded desktop");
    let addr = handle.addr();
    for mode in [
        "safe_auto",
        "full_auto",
        "plan_only",
        "ask_all",
        "auto_edit",
        "invalid",
    ] {
        let body = serde_json::json!({
            "session_id": format!("new-{mode}"), "model_id": "local", "provider_id": "local",
            "timestamp_ms": 1, "initial_permission_mode": mode
        });
        let (status, _, bytes) = send_http(addr, Method::POST, "/v1/sessions", Some(body)).await;
        if mode == "invalid" {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            continue;
        }
        assert_eq!(status, StatusCode::CREATED);
        let summary: serde_json::Value = serde_json::from_slice(&bytes).expect("session");
        assert_eq!(summary["permission_mode"], mode);
    }
    let (_, _, bytes) = send_http(addr, Method::GET, "/v1/sessions", None).await;
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&bytes).expect("sessions");
    assert_eq!(rows.len(), 5);
    for row in rows {
        assert_eq!(
            row["session_id"],
            format!("new-{}", row["permission_mode"].as_str().unwrap())
        );
    }
    handle.shutdown();
}

#[tokio::test]
async fn w1b_review_workbench_timeline_palette_and_git_diff_route() {
    let tmp = TempDir::new().expect("tempdir");
    // Initialize a tiny git repo with one committed file and one local modification.
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(tmp.path())
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "w1b@example.local"]);
    run_git(&["config", "user.name", "W1B Tester"]);
    std::fs::write(tmp.path().join("hello.txt"), "line1\nline2\n").expect("write hello.txt");
    run_git(&["add", "hello.txt"]);
    run_git(&["commit", "-m", "init"]);
    std::fs::write(tmp.path().join("hello.txt"), "line1\nline2-edited\nline3\n")
        .expect("modify hello.txt");

    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(Arc::clone(&bridge)),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start embedded desktop");
    let addr = handle.addr();

    // 1. Verify new JS assets are embedded and served with javascript MIME.
    for path in ["/timeline.js", "/review_workbench.js"] {
        let (st, ct, body) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 for {path}");
        assert!(ct.contains("javascript"), "expected js MIME for {path}");
        assert!(!body.is_empty(), "{path} must be non-empty");
    }

    // 2. Verify zero external CDN links & zero forbidden DOM sinks across all UI assets.
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);
    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!content.contains(forbidden), "{path} contains {forbidden}");
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(
                !content.contains(cdn),
                "{path} must not reference CDN {cdn}"
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }
    for (name, text) in [("index.html", &html), ("styles.css", &css)] {
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(!text.contains(cdn), "{name} must not reference CDN {cdn}");
        }
    }

    // 3. Verify W1-B markers across HTML, CSS, and split JS.
    for marker in [
        "review-workbench-dialog",
        "review-confirm-dialog",
        "btn-rw-feed-annotations",
        "data-diff-mode=\"split\"",
        "data-diff-mode=\"unified\"",
        "command-palette-dialog",
        "cmd-palette-input",
        "topbar-permission-pill",
        "native-win-controls",
        "btn-win-minimize",
        "btn-win-maximize",
        "btn-win-close",
        "data-win-drag=\"true\"",
        "sysmetrics-card",
        "btn-sysmetrics-toggle",
        "sysmetrics-spark-svg",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W1-B marker: {marker}"
        );
    }
    for marker in [
        "/v1/workspace/diff",
        "buildSplitDiffView",
        "kind-timeline",
        "timeline-step",
        "sandbox_probe",
        "offloaded_handle",
        "Alt+Y",
        "Alt+N",
        "setPermissionMode",
        "geek_tui",
        "MAX_DOM_CARDS = 80",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W1-B marker: {marker}"
        );
    }
    assert!(
        css.contains(".review-workbench-dialog")
            && css.contains(".diff-split-grid")
            && css.contains(".cmd-palette-dialog")
            && css.contains(".timeline-step"),
        "styles.css missing W1-B layout classes"
    );

    // 4. Verify Embedded GET /v1/workspace/diff and permission-mode switch.
    let (st, _, diff_bytes) = send_http(addr, Method::GET, "/v1/workspace/diff", None).await;
    assert_eq!(st, StatusCode::OK);
    let diff_json: serde_json::Value = serde_json::from_slice(&diff_bytes).expect("parse git diff");
    let diff_text = diff_json["diff_text"].as_str().unwrap_or("");
    assert!(diff_text.contains("-line2") && diff_text.contains("+line2-edited"));
    assert!(
        diff_json["changed_files"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("hello.txt")))
    );

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "w1b-perm".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, perm_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/w1b-perm/permission-mode",
        Some(serde_json::json!({ "permission_mode": "auto_edit" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&perm_bytes).contains("\"permission_mode\":\"auto_edit\""));

    let (st, _, bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/w1b-perm/permission-mode",
        Some(serde_json::json!({ "permission_mode": "full_auto" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let summary: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(summary["session_id"], "w1b-perm");
    assert_eq!(summary["permission_mode"], "full_auto");
    let (st, _, bytes) = send_http(addr, Method::GET, "/v1/sessions", None).await;
    assert_eq!(st, StatusCode::OK);
    let sessions: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert!(
        sessions
            .iter()
            .any(|s| s["session_id"] == "w1b-perm" && s["permission_mode"] == "full_auto")
    );

    // 5. Verify Attached mode proxies GET /v1/workspace/diff -> upstream /v1/workspace/diff.
    let upstream = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start upstream bridge");
    let attached = start_desktop_server(
        DesktopBackend::Attached {
            bridge_url: Url::parse(&upstream.base_url()).expect("parse upstream url"),
        },
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start attached desktop");
    let (st, _, p_diff_bytes) =
        send_http(attached.addr(), Method::GET, "/v1/workspace/diff", None).await;
    assert_eq!(st, StatusCode::OK);
    let p_diff: serde_json::Value =
        serde_json::from_slice(&p_diff_bytes).expect("parse proxy diff");
    assert!(
        p_diff["diff_text"]
            .as_str()
            .unwrap_or("")
            .contains("+line2-edited")
    );

    attached.shutdown();
    upstream.shutdown();
    handle.shutdown();
}

#[tokio::test]
async fn workspace_tree_git_overview_and_reveal_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"workspace-overview-card\"",
        "id=\"ws-recent-list\"",
        "id=\"ws-worktrees-list\"",
        "id=\"quick-ws-recent-list\"",
        "id=\"btn-companion-file-copy-path\"",
        "id=\"btn-companion-file-reveal\"",
        "id=\"btn-ws-reveal-root\"",
        "id=\"btn-ws-open-files\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing workspace upgrade marker: {marker}"
        );
    }

    for marker in [
        "getWorkspaceTree",
        "getWorkspaceGitInfo",
        "revealWorkspacePath",
        "onWorkspaceChanged",
        "soma.recentWorkspaces.v1",
        "refreshWorkspaceOverview",
        "resetCompanionFileTree",
    ] {
        assert!(
            combined_js.contains(marker),
            "JS missing workspace upgrade marker: {marker}"
        );
    }

    for marker in [
        ".ws-overview-grid",
        ".ws-recent-chip",
        ".ws-worktree-row",
        ".tree-dir-row",
        ".ws-fold-details",
    ] {
        assert!(
            css.contains(marker),
            "CSS missing workspace upgrade class: {marker}"
        );
    }

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws_tree_test");
    std::fs::create_dir_all(ws.join("src")).expect("create src");
    std::fs::create_dir_all(ws.join("docs")).expect("create docs");
    std::fs::create_dir_all(ws.join(".git")).expect("create .git");
    std::fs::write(ws.join("src/a.rs"), "fn main() {}\n").expect("write a.rs");
    std::fs::write(ws.join("docs/readme.md"), "# hello\n").expect("write readme.md");
    std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
        .expect("write Cargo.toml");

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

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/workspace",
        Some(serde_json::json!({ "workspace_root": ws.to_string_lossy() })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Root level: folders first (docs, src), skips .git, does not flatten src/a.rs.
    let (st, _, root_bytes) = send_http(addr, Method::GET, "/desktop/workspace-tree", None).await;
    assert_eq!(st, StatusCode::OK);
    let root_json: serde_json::Value = serde_json::from_slice(&root_bytes).expect("parse tree");
    let entries = root_json["entries"].as_array().expect("entries array");
    assert_eq!(entries[0]["name"], "docs");
    assert_eq!(entries[0]["is_dir"], true);
    assert_eq!(entries[1]["name"], "src");
    assert_eq!(entries[1]["is_dir"], true);
    assert!(entries.iter().all(|e| e["name"] != ".git"));
    assert!(entries.iter().all(|e| e["path"] != "src/a.rs"));

    // Expand src -> sees src/a.rs.
    let (st, _, src_bytes) =
        send_http(addr, Method::GET, "/desktop/workspace-tree?dir=src", None).await;
    assert_eq!(st, StatusCode::OK);
    let src_json: serde_json::Value = serde_json::from_slice(&src_bytes).expect("parse src tree");
    assert_eq!(src_json["entries"][0]["path"], "src/a.rs");

    // Traversal rejected.
    let (st, _, _) = send_http(
        addr,
        Method::GET,
        "/desktop/workspace-tree?dir=..%2Fescape",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Git info returns 200 OK even for non-git dir.
    let (st, _, git_bytes) =
        send_http(addr, Method::GET, "/desktop/workspace-git-info", None).await;
    assert_eq!(st, StatusCode::OK);
    let git_json: serde_json::Value = serde_json::from_slice(&git_bytes).expect("parse git info");
    assert_eq!(git_json["ok"], true);
    assert!(git_json.get("is_git").is_some());

    // Reveal dry_run accepts valid relative file and rejects escape.
    let (st, _, rev_bytes) = send_http(
        addr,
        Method::POST,
        "/desktop/reveal-path",
        Some(serde_json::json!({ "rel_path": "src/a.rs", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rev_json: serde_json::Value = serde_json::from_slice(&rev_bytes).expect("parse reveal");
    assert_eq!(rev_json["ok"], true);
    assert_eq!(rev_json["revealed"], false);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/reveal-path",
        Some(serde_json::json!({ "rel_path": "../escape", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Leading slash absolute path must be rejected (not silently stripped to relative).
    let (st, _, _) = send_http(
        addr,
        Method::GET,
        "/desktop/workspace-tree?dir=%2Fsrc",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/reveal-path",
        Some(serde_json::json!({ "rel_path": "/src/a.rs", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    handle.shutdown();
}

#[tokio::test]
async fn window_event_rejects_malformed_json_and_redacts_handle_debug() {
    use http_body_util::Full;
    use hyper::body::Bytes;
    let tmp = TempDir::new().expect("tempdir");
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
    let dbg = format!("{handle:?}");
    assert!(
        dbg.contains("<redacted>"),
        "debug must redact auth_token: {dbg}"
    );
    assert!(
        !dbg.contains(handle.auth_token()),
        "debug leaked raw auth_token"
    );

    let addr = handle.addr();
    let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = hyper::Request::builder()
        .method(Method::POST)
        .uri("/desktop/window-closed")
        .header(hyper::header::HOST, format!("127.0.0.1:{}", addr.port()))
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .header("x-soma-token", handle.auth_token())
        .body(Full::new(Bytes::from_static(b"{not-json")))
        .expect("build req");
    let resp = sender.send_request(req).await.expect("send req");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    handle.shutdown();
}

#[tokio::test]
async fn system_metrics_route_requires_auth_and_returns_valid_json() {
    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;

    let tmp = TempDir::new().expect("tempdir");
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

    let unauth_req = hyper::Request::builder()
        .method(Method::GET)
        .uri("/desktop/system-metrics")
        .header(hyper::header::HOST, format!("127.0.0.1:{}", addr.port()))
        .body(Full::new(Bytes::new()))
        .expect("build unauth req");
    let stream1 = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let (mut sender1, conn1) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream1))
            .await
            .expect("handshake");
    tokio::spawn(async move {
        let _ = conn1.await;
    });
    let unauth_resp = sender1.send_request(unauth_req).await.expect("send unauth");
    assert!(crate::security::is_protected_api_path(
        "/desktop/system-metrics"
    ));
    assert_eq!(unauth_resp.status(), StatusCode::OK);

    let auth_req = hyper::Request::builder()
        .method(Method::GET)
        .uri("/desktop/system-metrics")
        .header(hyper::header::HOST, format!("127.0.0.1:{}", addr.port()))
        .header("x-soma-token", handle.auth_token())
        .body(Full::new(Bytes::new()))
        .expect("build auth req");
    let stream2 = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let (mut sender2, conn2) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream2))
            .await
            .expect("handshake");
    tokio::spawn(async move {
        let _ = conn2.await;
    });
    let auth_resp = sender2.send_request(auth_req).await.expect("send auth");
    assert_eq!(auth_resp.status(), StatusCode::OK);
    let body = auth_resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let parsed: serde_json::Value = serde_json::from_slice(&body).expect("valid metrics json");
    assert_eq!(parsed["ok"].as_bool(), Some(true));
    assert!(
        parsed["platform"].as_str().is_some_and(|s| !s.is_empty()),
        "platform field must be non-empty: {parsed}"
    );

    handle.shutdown();
}

#[test]
fn right_drawer_close_avoids_sidebar_flash() {
    let (_, panels_bytes) = crate::assets::lookup_asset("/panels.js").expect("panels.js");
    let panels_js = std::str::from_utf8(panels_bytes).expect("utf8");
    assert!(
        !panels_js.contains("classList.remove(\"is-modal-sheet\")"),
        "closing #right-drawer must keep is-modal-sheet so it never falls back into right-rail flex flow"
    );

    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css");
    let css = std::str::from_utf8(css_bytes).expect("utf8");
    let collapsed_rule = css
        .split("html[data-mode=\"studio\"] .right-drawer.is-collapsed")
        .nth(1)
        .and_then(|s| s.split('}').next())
        .expect("collapsed right-drawer rule");
    assert!(
        collapsed_rule.contains("display: none !important;"),
        "collapsed .right-drawer must immediately leave flex flow: {collapsed_rule}"
    );
    assert!(
        collapsed_rule.contains("transition: none !important;"),
        "collapsed .right-drawer must disable width-shrink transition: {collapsed_rule}"
    );
}

#[test]
fn approval_card_contract_blocks_non_persistable_rules_upfront() {
    let js = include_str!("../ui/render_approvals.js");
    for marker in [
        "persist_rule_blocked_reason",
        "resolveRulePersistState",
        "localizeApprovalRuleReason",
        "is-rule-blocked",
        "approval-rule-note",
    ] {
        assert!(
            js.contains(marker),
            "render_approvals.js must contain '{marker}'"
        );
    }
    assert!(
        !js.contains("allButtons.some((b) => b.disabled)"),
        "render_approvals.js must not gate doResolve on pre-disabled scope buttons"
    );

    let css = include_str!("../ui/styles/02-stream-chat.css");
    assert!(
        css.contains(".btn-approve-scope.is-rule-blocked"),
        "02-stream-chat.css must style .btn-approve-scope.is-rule-blocked"
    );
    assert!(
        css.contains(".approval-rule-note"),
        "02-stream-chat.css must style .approval-rule-note"
    );
}

#[test]
fn desktop_ui_contract_sweep_guards_preconditions_and_payloads() {
    let api_js = include_str!("../ui/api.js");
    for marker in [
        "localizeApiError",
        "err.status = res.status",
        "err.rawMessage = rawMsg",
    ] {
        assert!(api_js.contains(marker), "api.js must contain '{marker}'");
    }

    let gw_js = include_str!("../ui/gateway_drawer.js");
    assert!(
        gw_js.contains("resolvedApiKeyEnv") && gw_js.contains("loadProviders()"),
        "gateway_drawer.js retry must resolve api_key_env fallback"
    );

    let events_js = include_str!("../ui/events.js");
    assert!(
        events_js.contains("requireActiveSession"),
        "events.js slash commands must guard activeSessionId"
    );

    let palette_js = include_str!("../ui/command_palette.js");
    assert!(
        palette_js.contains("if (!targetSid)") && palette_js.contains("return true;"),
        "command_palette.js switchPermissionModeRemote must guard session and return bool"
    );

    let composer_js = include_str!("../ui/composer_ux.js");
    assert!(
        composer_js.contains("cancelRes.cancelled === false"),
        "composer_ux.js steerQueuedMessage must handle cancelTurn returning false"
    );

    let ws_js = include_str!("../ui/companion_workspace.js");
    assert!(
        ws_js.contains("extractDiffFiles") && ws_js.contains("ln.text"),
        "companion_workspace.js must support parsed_files and ln.text"
    );

    let term_js = include_str!("../ui/companion_terminal.js");
    for marker in [
        "\"output\" in payload",
        "payload.ok === false",
        "err.status === 404 || err.status === 501",
        "terminalExited",
        "API.terminalPoll(reqSid, pollOffset)",
    ] {
        assert!(
            term_js.contains(marker),
            "companion_terminal.js must contain '{marker}'"
        );
    }
    assert!(
        !term_js.contains("API.terminalPoll(reqSid, { offset:"),
        "companion_terminal.js must pass numeric offset to terminalPoll"
    );

    let rw_js = include_str!("../ui/review_workbench.js");
    for marker in [
        "const hasCommitChanges = !state.reviewDiffData.clean && files.length > 0;",
        "if (submitBtn) submitBtn.disabled = false;",
    ] {
        assert!(
            rw_js.contains(marker),
            "review_workbench.js must contain '{marker}'"
        );
    }

    let harness_js = include_str!("../ui/panel_harness.js");
    assert!(
        harness_js.contains("const isCandidate") && harness_js.contains("const isPromoted"),
        "panel_harness.js must gate memory candidate actions by status"
    );

    let synoe_js = include_str!("../ui/panel_synoe_phase1.js");
    assert!(
        synoe_js.contains("const isTerminal") && synoe_js.contains("const canPause"),
        "panel_synoe_phase1.js must disable terminal task actions"
    );

    let auto_js = include_str!("../ui/panel_automation.js");
    assert!(
        auto_js.contains("if (!cronVal && !hasRunAt)"),
        "panel_automation.js must require cron_expr or run_at_ms"
    );
}
