use super::*;

#[tokio::test]
async fn p0_p2_desktop_ux_upgrade_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    assert!(
        crate::assets::JS_ASSET_PATHS.contains(&"/companion_terminal.js"),
        "JS_ASSET_PATHS must include /companion_terminal.js"
    );

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"model-quick-popover\"",
        "id=\"model-profiles-list\"",
        "id=\"gw-profile-name\"",
        "id=\"composer-add-popover\"",
        "id=\"btn-composer-capture-region\"",
        "id=\"btn-composer-capture-full\"",
        "id=\"btn-quick-pick-folder\"",
        "id=\"btn-ws-pick-folder\"",
        "id=\"toggle-desktop-notify\"",
        "id=\"tab-companion-terminal\"",
        "id=\"companion-pane-terminal\"",
        "id=\"companion-terminal-output\"",
        "id=\"companion-terminal-input\"",
        "/companion_terminal.js",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing P0-P2 marker: {marker}"
        );
    }

    for marker in [
        "safeLinkHref",
        "buildMathNode",
        "appendHighlightedCode",
        "buildMermaidBlock",
        "table-wrapper",
        "soma.gatewayProfiles.v1",
        "inMemoryProfileKeys",
        "pickFolder",
        "captureScreenshot",
        "sendDesktopNotification",
        "notifyDesktopIfBackground",
        "syncDeferredFeedCards",
        "bindCompanionTerminalEvents",
    ] {
        assert!(
            combined_js.contains(marker),
            "JS assets missing P0-P2 marker: {marker}"
        );
    }

    for marker in [
        ".table-wrapper",
        ".rich-table",
        ".tok-kw",
        ".math-frac",
        ".mermaid-svg",
        ".is-deferred-render",
        ".model-quick-popover",
        ".composer-add-popover",
        ".companion-terminal-output",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing P0-P2 class: {marker}"
        );
    }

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

    // Verify /companion_terminal.js is served.
    let (st, ct, _) = send_http(addr, Method::GET, "/companion_terminal.js", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("javascript"));

    // Verify /desktop/notify dry_run returns 200 without popping an OS toast.
    let (st, _, notify_bytes) = send_http(
        addr,
        Method::POST,
        "/desktop/notify",
        Some(serde_json::json!({
            "title": "Test Title",
            "body": "Hello Desktop",
            "dry_run": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let notify_json: serde_json::Value =
        serde_json::from_slice(&notify_bytes).expect("parse notify response");
    assert_eq!(notify_json["ok"], true);
    assert_eq!(notify_json["dispatched"], false);

    // Validation guards.
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/notify",
        Some(serde_json::json!({ "title": "   ", "body": "empty title", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/pick-folder",
        Some(serde_json::json!({ "initial_dir": "bad\u{0}path" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/capture-screenshot",
        Some(serde_json::json!({ "mode": "invalid" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    handle.shutdown();
}

#[test]
fn sidebar_multi_workspace_manager_markers_and_invariants() {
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
        "id=\"btn-add-workspace\"",
        "id=\"btn-add-workspace-path\"",
        "id=\"btn-ws-sidebar-options\"",
        "id=\"ws-sidebar-options-popover\"",
        "id=\"ws-add-path-popover\"",
        "id=\"ws-add-path-form\"",
        "id=\"session-more-popover\"",
        "id=\"session-rename-form\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing sidebar workspace manager marker: {marker}"
        );
    }

    for marker in [
        "soma.pinnedWorkspaces.v1",
        "soma.pinnedSessions.v1",
        "soma.archivedSessions.v1",
        "soma.sessionAliases.v1",
        "createQuickSessionInWorkspace",
        "展开其余",
        "togglePinSession",
        "toggleArchiveSession",
        "setSessionAlias",
    ] {
        assert!(
            combined_js.contains(marker),
            "JS missing sidebar workspace manager marker: {marker}"
        );
    }

    for marker in [
        ".ws-folder-icon",
        ".ws-group-hover-actions",
        ".session-hover-actions",
        ".session-group-more-btn",
        ".ws-sidebar-options-popover",
        ".ws-add-path-popover",
        ".session-more-popover",
    ] {
        assert!(
            css.contains(marker),
            "CSS missing sidebar workspace manager class: {marker}"
        );
    }
}

#[test]
fn desktop_ui_assets_enforce_gateway_auth_and_error_dedupe_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        for cdn in ["cdn.jsdelivr.net", "unpkg.com", "cdnjs.cloudflare.com"] {
            assert!(!text.contains(cdn), "{path} must not reference CDN {cdn}");
        }
        all_js.push_str(&text);
        all_js.push('\n');
    }

    assert!(!html.contains("innerHTML"));
    for cdn in [
        "cdn.jsdelivr.net",
        "unpkg.com",
        "cdnjs.cloudflare.com",
        "fonts.googleapis.com",
    ] {
        assert!(!html.contains(cdn), "index.html must not reference {cdn}");
        assert!(!css.contains(cdn), "styles.css must not reference {cdn}");
    }

    for marker in [
        "gatewayNeedsAuth",
        "has_auth",
        "isDuplicateTurnFailure",
        "recordTurnFailure",
        "formatFailureToast",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing expected contract marker: {marker}"
        );
    }
}

#[test]
fn desktop_ui_assets_enforce_dsh_companion_workbench_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        for cdn in ["cdn.jsdelivr.net", "unpkg.com", "cdnjs.cloudflare.com"] {
            assert!(!text.contains(cdn), "{path} must not reference CDN {cdn}");
        }
        all_js.push_str(&text);
        all_js.push('\n');
    }

    assert!(!html.contains("innerHTML"));
    for marker in [
        "id=\"btn-companion-fullscreen\"",
        "id=\"companion-file-tabs\"",
        "id=\"btn-companion-file-close-all\"",
        "aria-label=\"右侧会话工作台\"",
        "aria-label=\"管理与控制台子页\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing DSH companion contract marker: {marker}"
        );
    }

    for marker in [
        ".companion-sidebar.is-fullscreen",
        ".companion-file-tabs",
        ".companion-file-tab",
        ".rich-file-link",
        ".timeline-step-actions",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing DSH companion contract marker: {marker}"
        );
    }

    for marker in [
        "setCompanionFullscreen",
        "syncCompanionForSession",
        "openFileInCompanion",
        "openUrlInCompanion",
        "extractWorkspaceFileRef",
        "restoreCompanionWorkspaceForSession",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing DSH companion contract marker: {marker}"
        );
    }
}

#[test]
fn model_hub_ui_markers_and_security_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);
    let (_, gw_js_bytes) =
        crate::assets::lookup_asset("/gateway_drawer.js").expect("gateway_drawer.js asset");
    let gw_js = String::from_utf8_lossy(gw_js_bytes);

    for marker in [
        "class=\"soma-dialog gw-hub-dialog\"",
        "id=\"gw-provider-list\"",
        "id=\"btn-gw-new-provider\"",
        "id=\"btn-gw-scan-local\"",
        "id=\"gw-local-discover-bar\"",
        "data-gw-preset=\"openrouter\"",
        "data-gw-preset=\"siliconflow\"",
        "data-gw-preset=\"zhipu\"",
        "data-gw-preset=\"kimi\"",
        "data-gw-preset=\"qwen\"",
        "data-gw-preset=\"lmstudio\"",
        "id=\"btn-gw-fetch-models\"",
        "id=\"gw-fetched-models-box\"",
        "id=\"gw-endpoint-fix-bar\"",
        "id=\"btn-gw-fix-endpoint\"",
        "id=\"gw-storage-vault\"",
        "id=\"gw-vault-key-hint\"",
        "id=\"btn-gw-delete-vault-key\"",
        "id=\"gw-tier-routing-details\"",
        "id=\"gw-tier-planner\"",
        "id=\"gw-tier-executor\"",
        "id=\"gw-tier-fast\"",
        "id=\"gw-tier-fallback\"",
        "id=\"btn-gw-save-tiers\"",
        "id=\"model-popover-search\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing Model Hub marker: {marker}"
        );
    }

    assert!(!html.contains("data-gw-preset=\"axon\""));
    assert!(!css.contains("prefers-color-scheme"));
    assert!(!gw_js.contains("innerHTML"));
    assert!(!gw_js.contains("outerHTML"));
    assert!(!gw_js.contains("insertAdjacentHTML"));

    for css_marker in [
        ".gw-hub-dialog",
        ".gw-hub-layout",
        ".gw-provider-item",
        ".gw-fetched-models-box",
        ".gw-vault-key-hint",
        ".gw-tier-routing",
        ".model-popover-group-title",
    ] {
        assert!(
            css.contains(css_marker),
            "styles.css missing Model Hub class: {css_marker}"
        );
    }
}

#[tokio::test]
async fn model_hub_vault_discovery_and_gateway_proxy_e2e() {
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use tokio::net::TcpListener;

    // Mock loopback OpenAI-compatible provider returning /v1/models and validating Bearer header.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let _mock_addr = listener.local_addr().expect("mock addr");
    let expected_key = "mock-e2e-dpapi-secret-42";
    let mock_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let key_copy = expected_key;
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let auth = req
                        .headers()
                        .get(http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let path = req.uri().path().to_string();
                    async move {
                        let resp = if path == "/v1/models" && auth == format!("Bearer {key_copy}") {
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(
                                    r#"{"data":[{"id":"mock-alpha"},{"id":"mock-beta"}]}"#,
                                )))
                                .unwrap()
                        } else if path == "/models" {
                            hyper::Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::from("missing v1")))
                                .unwrap()
                        } else {
                            hyper::Response::builder()
                                .status(StatusCode::UNAUTHORIZED)
                                .body(Full::new(Bytes::from("bad auth")))
                                .unwrap()
                        };
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = srv_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let spawner: Arc<dyn TuiSpawner> = Arc::new(DryRunTuiSpawner);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        spawner,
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

    // 1. Vault status initially empty.
    let (st, _, body) = send_http(addr, Method::GET, "/desktop/vault/status", None).await;
    assert_eq!(st, StatusCode::OK);
    let status_json: serde_json::Value = serde_json::from_slice(&body).expect("status json");
    assert_eq!(status_json["ok"], true);
    assert_eq!(status_json["saved_providers"], serde_json::json!([]));

    // 2. Local discovery endpoint responds cleanly.
    let (st, _, body) = send_http(addr, Method::GET, "/desktop/discover-local-models", None).await;
    assert_eq!(st, StatusCode::OK);
    let disc_json: serde_json::Value = serde_json::from_slice(&body).expect("disc json");
    assert_eq!(disc_json["ok"], true);
    assert!(disc_json["discovered"].is_array());

    // 3. Activate saving key to DPAPI vault on Windows (skip DPAPI assertions on non-Windows).
    #[cfg(target_os = "windows")]
    {
        let endpoint = format!("http://{_mock_addr}/v1");
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/gateway/activate",
            Some(serde_json::json!({
                "provider_id": "mock-hub",
                "api_format": "openai_compat",
                "endpoint_url": endpoint,
                "default_model": "mock-alpha",
                "api_key": expected_key,
                "save_to_vault": true,
                "use_vault": false,
                "vault_key_id": "mock-hub",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let body_text = String::from_utf8_lossy(&body);
        assert!(
            !body_text.contains(expected_key),
            "activate response must never echo raw API key"
        );
        let act_json: serde_json::Value = serde_json::from_slice(&body).expect("act json");
        assert_eq!(act_json["ok"], true);
        assert_eq!(act_json["vault_saved"], true);
        assert_eq!(act_json["saved_providers"], serde_json::json!(["mock-hub"]));

        // Vault ciphertext file on disk must never contain plaintext key.
        let vault_raw = std::fs::read_to_string(tmp.path().join("key-vault.dpapi.json"))
            .expect("read vault file");
        assert!(!vault_raw.contains(expected_key));

        // 4. Probe via use_vault=true without resending api_key returns models list!
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/gateway/test",
            Some(serde_json::json!({
                "provider_id": "mock-hub",
                "api_format": "openai_compat",
                "endpoint_url": endpoint,
                "default_model": "mock-alpha",
                "use_vault": true,
                "vault_key_id": "mock-hub",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let test_json: serde_json::Value = serde_json::from_slice(&body).expect("test json");
        assert_eq!(test_json["ok"], true);
        assert_eq!(
            test_json["models"],
            serde_json::json!(["mock-alpha", "mock-beta"])
        );
        assert!(!String::from_utf8_lossy(&body).contains(expected_key));

        // 5. Re-activate using vault key only (empty api_key).
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/gateway/activate",
            Some(serde_json::json!({
                "provider_id": "mock-hub",
                "api_format": "openai_compat",
                "endpoint_url": endpoint,
                "default_model": "mock-beta",
                "use_vault": true,
                "vault_key_id": "mock-hub",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let react_json: serde_json::Value = serde_json::from_slice(&body).expect("react json");
        assert_eq!(react_json["gateway"]["has_auth"], true);
        assert_eq!(react_json["gateway"]["default_model"], "mock-beta");

        // 6. Delete vault key.
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/vault/delete",
            Some(serde_json::json!({ "provider_id": "mock-hub" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let del_json: serde_json::Value = serde_json::from_slice(&body).expect("del json");
        assert_eq!(del_json["saved_providers"], serde_json::json!([]));
    }

    handle.shutdown();
    mock_task.abort();
}

#[test]
fn companion_start_launcher_capsules_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        all_js.push_str(&text);
        all_js.push('\n');
    }

    assert!(!html.contains("innerHTML"));

    for marker in [
        "id=\"tab-companion-start\"",
        "id=\"companion-start-sep\"",
        "data-companion-tab-item=\"files\"",
        "data-close-companion-tab=\"files\"",
        "id=\"companion-pane-start\"",
        "id=\"companion-launcher-grid\"",
        "id=\"btn-companion-launcher-more\"",
        "id=\"companion-launcher-more-grid\"",
        "data-companion-tab=\"start\"",
        "data-launcher-action=\"files\"",
        "data-launcher-action=\"diff\"",
        "data-launcher-action=\"subagents\"",
        "data-launcher-action=\"waiting\"",
        "data-launcher-action=\"terminal\"",
        "data-launcher-action=\"browser\"",
        "data-launcher-action=\"plugins\"",
        "data-launcher-action=\"tokens\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing companion start launcher marker: {marker}"
        );
    }

    for marker in [
        ".companion-launcher-grid",
        ".companion-capsule-btn",
        ".companion-capsule-btn.is-more-toggle",
        "@container companion-pane",
        ".companion-tab-item",
        ".companion-tab-close",
        "[data-tab-source=\"ai\"]",
        "--companion-open-w",
        "min-width: min(var(--companion-open-w), 100vw)",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing companion start launcher class: {marker}"
        );
    }
    assert!(
        !css.contains(
            ".companion-sidebar[data-companion-tab=\"start\"] .companion-tab:not(.companion-start-tab)"
        ),
        "styles.css must not hide all opened subpage tabs on start tab"
    );

    for marker in [
        "handleLauncherAction",
        "companion-start-waiting-badge",
        "companion-start-subagents-badge",
        "registerAiCompanionTab",
        "closeCompanionTab",
        "soma.companionOpenedTabs.v1",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing companion start launcher marker: {marker}"
        );
    }

    let (_, render_chat_bytes) =
        crate::assets::lookup_asset("/render_chat.js").expect("render_chat.js asset");
    let render_chat = String::from_utf8_lossy(render_chat_bytes);
    assert!(
        render_chat.contains("const visibleSegs = segs.filter("),
        "render_chat.js must filter turn_appended segments to visible user/assistant messages"
    );
    assert!(
        !render_chat.contains("[${s.kind}]"),
        "render_chat.js must not leak internal segment kinds like [developer]/[system] into chat feed"
    );
}

#[test]
fn chat_timeline_and_reasoning_fold_contract() {
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        all_js.push_str(&text);
        all_js.push('\n');
    }

    for marker in [
        ".timeline-fold",
        ".timeline-fold-summary",
        ".reasoning-fold",
        ".reasoning-fold-summary",
        ".reasoning-fold-body",
        ".reasoning-fold-text",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing fold contract class: {marker}"
        );
    }

    for marker in [
        "finalizeReasoningFold",
        "finalizePendingTimeline",
        "markTimelineTurnEmptyComplete",
        "extractThinkBlocks",
        "renderAssistantBody",
        "reasoning-fold",
        "timeline-fold",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing fold contract marker: {marker}"
        );
    }
}

#[tokio::test]
async fn startup_auto_restores_gateway_key_from_vault_without_frontend() {
    let (_, html_bytes) = crate::assets::lookup_asset("/index.html").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    assert!(
        html.contains(r#"id="gw-storage-vault" value="vault" checked"#),
        "index.html must default storage mode radio to OS encrypted vault"
    );

    #[cfg(target_os = "windows")]
    {
        let tmp = TempDir::new().expect("tempdir");
        let bridge1 = open_temp_bridge(&tmp);
        let handle1 = start_desktop_server(
            DesktopBackend::Embedded(bridge1),
            Arc::new(DryRunTuiSpawner),
            DesktopServerConfig {
                host: "127.0.0.1".to_string(),
                port: 0,
                engine_url: None,
                data_dir: tmp.path().to_path_buf(),
            },
        )
        .await
        .expect("start first desktop server");
        let (st_act, _, _) = send_http(
            handle1.addr(),
            Method::POST,
            "/desktop/gateway/activate",
            Some(serde_json::json!({
                "provider_id": "auto-vault-test",
                "endpoint_url": "http://127.0.0.1:19999/v1",
                "default_model": "test-model",
                "api_format": "openai_compat",
                "api_key": "sk-vault-auto-123",
                "save_to_vault": true,
                "use_vault": false,
                "vault_key_id": "auto-vault-test"
            })),
        )
        .await;
        assert_eq!(st_act, StatusCode::OK);
        let (st_cfg, _, _) = send_http(
            handle1.addr(),
            Method::POST,
            "/v1/config",
            Some(serde_json::json!({
                "gateway": {
                    "provider_id": "auto-vault-test",
                    "endpoint_url": "http://127.0.0.1:19999/v1",
                    "default_model": "test-model",
                    "api_format": "openai_compat"
                }
            })),
        )
        .await;
        assert_eq!(st_cfg, StatusCode::OK);
        handle1.shutdown();

        // Fresh bridge with no frontend localStorage and no activate call.
        let bridge2 = open_temp_bridge(&tmp);
        assert!(!bridge2.gateway_status().has_auth);
        let handle2 = start_desktop_server(
            DesktopBackend::Embedded(bridge2),
            Arc::new(DryRunTuiSpawner),
            DesktopServerConfig {
                host: "127.0.0.1".to_string(),
                port: 0,
                engine_url: None,
                data_dir: tmp.path().to_path_buf(),
            },
        )
        .await
        .expect("start second desktop server");
        let (st, _, body) = send_http(handle2.addr(), Method::GET, "/v1/gateway", None).await;
        assert_eq!(st, StatusCode::OK);
        let gw: serde_json::Value = serde_json::from_slice(&body).expect("parse gateway");
        assert_eq!(gw["configured"], true);
        assert_eq!(gw["has_auth"], true);
        assert_eq!(gw["provider_id"], "auto-vault-test");
        assert_eq!(gw["default_model"], "test-model");
        handle2.shutdown();
    }
}
