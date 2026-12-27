use super::*;

#[tokio::test]
async fn w2_autonomy_ui_markers_pure_dom_and_routes() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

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
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for (name, text) in [("index.html", &html), ("styles.css", &css)] {
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            if name == "index.html" {
                assert!(!text.contains(forbidden), "{name} contains {forbidden}");
            }
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(!text.contains(cdn), "{name} must not reference CDN {cdn}");
        }
    }

    // New HTML element IDs
    for marker in [
        "id=\"lsp-status-pill\"",
        "id=\"composer-tier-select\"",
        "id=\"memory-evolve-card\"",
        "id=\"evolve-candidates-list\"",
        "id=\"btn-run-reflect\"",
        "id=\"btn-refresh-candidates\"",
        "value=\"planner\"",
        "value=\"executor\"",
        "value=\"fast\"",
        "value=\"fallback\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W2 autonomy marker: {marker}"
        );
    }

    // 3-level approval, Plan Review, LSP, Model Tier, Self-Evolving Memory & SSE handlers
    for marker in [
        "getLspStatus",
        "getPlanReview",
        "resolvePlanReview",
        "getModelTier",
        "setModelTier",
        "reflectSession",
        "listEvolvedCandidates",
        "gateEvolvedCandidate",
        "promoteEvolvedCandidate",
        "rollbackEvolvedCandidate",
        "允许一次",
        "本会话允许",
        "永久规则",
        "拒绝",
        "doResolve(true, \"once\")",
        "doResolve(true, \"session\")",
        "doResolve(true, \"always\")",
        "renderPlanReviewCard",
        "markPlanReviewResolved",
        "批准并执行",
        "驳回计划",
        "refreshLspStatus",
        "refreshModelTier",
        "refreshEvolvedCandidates",
        "runSessionReflection",
        "回归门禁",
        "晋升",
        "回滚",
        "case \"plan_review_proposed\":",
        "case \"plan_review_resolved\":",
        "case \"model_tier_switched\":",
        "case \"reflection_completed\":",
        "case \"memory_candidate_updated\":",
        "case \"notification\":",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W2 autonomy marker: {marker}"
        );
    }

    assert!(
        css.contains(".topbar-lsp-pill")
            && css.contains(".composer-tier-select")
            && css.contains(".kind-plan-review")
            && css.contains(".evolve-candidate-card"),
        "styles.css missing W2 autonomy classes"
    );

    // Embedded route smoke checks for the new soma-core endpoints.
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

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "w2-ui-smoke".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, lsp_bytes) = send_http(addr, Method::GET, "/v1/lsp/status", None).await;
    assert_eq!(st, StatusCode::OK);
    let lsp_json: serde_json::Value = serde_json::from_slice(&lsp_bytes).expect("parse lsp status");
    assert!(lsp_json.get("workspace_root").is_some());

    let (st, _, tier_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/w2-ui-smoke/model-tier",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let tier_json: serde_json::Value =
        serde_json::from_slice(&tier_bytes).expect("parse model tier");
    assert_eq!(tier_json["session_id"], "w2-ui-smoke");

    let (st, _, set_tier_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/w2-ui-smoke/model-tier",
        Some(serde_json::json!({ "tier": "planner" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let set_tier_json: serde_json::Value =
        serde_json::from_slice(&set_tier_bytes).expect("parse set model tier");
    assert_eq!(set_tier_json["tier"], "planner");

    let (st, _, plan_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/w2-ui-smoke/plan-review",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&plan_bytes).trim(), "null");

    let (st, _, cand_bytes) = send_http(addr, Method::GET, "/v1/memory/candidates", None).await;
    assert_eq!(st, StatusCode::OK);
    let cand_json: serde_json::Value =
        serde_json::from_slice(&cand_bytes).expect("parse candidates");
    assert!(cand_json.is_array());

    handle.shutdown();
}

#[tokio::test]
async fn w3c_minimal_landing_banner_and_zero_innerhtml_regression() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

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
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(!html.contains(forbidden), "index.html contains {forbidden}");
    }
    for cdn in [
        "unpkg.com",
        "jsdelivr.net",
        "cdnjs.",
        "fonts.googleapis.com",
    ] {
        assert!(!html.contains(cdn), "index.html references CDN {cdn}");
        assert!(!css.contains(cdn), "styles.css references CDN {cdn}");
    }

    // Minimalist centered empty workbench + primary composer workspace/model controls + dismissible offline banner.
    for marker in [
        "id=\"gateway-status-banner\"",
        "id=\"btn-banner-configure\"",
        "id=\"btn-banner-retry\"",
        "id=\"btn-banner-dryrun\"",
        "id=\"btn-banner-dismiss\"",
        "id=\"btn-composer-workspace\"",
        "id=\"btn-composer-model\"",
        "id=\"workspace-quick-popover\"",
        "id=\"quick-workspace-form\"",
        "id=\"btn-quick-open-tools\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W3-C marker: {marker}"
        );
    }
    assert!(
        !html.contains("id=\"composer-meta-strip\""),
        "redundant composer-meta-strip should be removed from index.html"
    );
    assert!(
        !html.contains("id=\"btn-topbar-review\""),
        "redundant btn-topbar-review should be removed from index.html"
    );

    for marker in [
        "syncGatewayBanner",
        "retryGatewayConnection",
        "gatewayBannerDismissed",
        "gatewayReachable",
        "tool_loading_mode",
        "quick-workspace-form",
        "e.shiftKey && e.key.toLowerCase() === \"t\"",
        "Ctrl+Shift+T",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W3-C marker: {marker}"
        );
    }

    for marker in [
        ".gateway-status-banner",
        ".gateway-status-banner.is-offline",
        ".workspace-quick-popover",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing W3-C class: {marker}"
        );
    }
    assert!(
        !css.contains("prefers-color-scheme"),
        "styles.css must rely on [data-effective-theme] / color-scheme instead of prefers-color-scheme"
    );
    assert!(
        !css.contains("#btn-topbar-review"),
        "styles.css must not keep the !important hide patch for #btn-topbar-review"
    );
    let favicon_svg =
        std::fs::read_to_string(ui_dir.join("favicon.svg")).expect("read favicon.svg");
    assert!(
        favicon_svg.contains("light-dark("),
        "favicon.svg should use light-dark() for consistent light/dark theme contrast"
    );

    // Embedded server smoke check for landing page, gateway status, config loading mode, and workspace switch.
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

    let (st, _, root_html) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&root_html).contains("gateway-status-banner"));

    let (st, _, gw_bytes) = send_http(addr, Method::GET, "/v1/gateway", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&gw_bytes).contains("\"configured\":false"));

    let (st, _, cfg_bytes) = send_http(addr, Method::GET, "/v1/config", None).await;
    assert_eq!(st, StatusCode::OK);
    let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_bytes).expect("parse config");
    assert!(cfg_json["config"]["tool_loading_mode"].is_string());

    let alt_ws = tmp.path().join("alt-project");
    std::fs::create_dir_all(&alt_ws).expect("create alt workspace");
    let (st, _, ws_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/workspace",
        Some(serde_json::json!({ "workspace_root": alt_ws.to_string_lossy() })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&ws_bytes).contains("alt-project"));

    handle.shutdown();
}

#[tokio::test]
async fn w4a_healthy_slots_and_race_review_pure_dom_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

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
            assert!(!content.contains(cdn), "{path} references CDN {cdn}");
        }
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"healthy-slots-bar\"",
        "id=\"healthy-slots-mode-badge\"",
        "id=\"btn-refresh-healthy-slots\"",
        "id=\"healthy-slots-online\"",
        "id=\"healthy-slots-degraded\"",
        "id=\"healthy-slots-coprocessor\"",
        "id=\"healthy-slots-detail-list\"",
        "id=\"race-review-card\"",
        "id=\"race-status-badge\"",
        "id=\"btn-refresh-race\"",
        "id=\"race-candidates-grid\"",
        "id=\"race-winner-diff-box\"",
        "id=\"race-apply-actions\"",
        "id=\"btn-race-preview-apply\"",
        "id=\"btn-race-confirm-apply\"",
        "id=\"race-apply-result-box\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W4-A marker: {marker}"
        );
    }

    for marker in [
        "getHealthySlots",
        "validatePlanDag",
        "runSessionRace",
        "getLatestRace",
        "refreshHealthySlots",
        "renderHealthySlots",
        "refreshLatestRace",
        "renderRaceReport",
        "previewRaceWinnerApply",
        "confirmRaceWinnerApply",
        "best_of_n_race_completed",
        "coprocessor_summary_ready",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W4-A marker: {marker}"
        );
    }

    for marker in [
        ".healthy-slots-bar",
        ".healthy-slots-strip",
        ".race-candidates-grid",
        ".race-candidate-card.is-winner",
        ".race-candidate-card.is-eliminated",
        ".race-apply-bar",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing W4-A class: {marker}"
        );
    }

    // Live embedded desktop server roundtrip: offline standalone healthy-slots (200),
    // plan/validate-dag, and empty race state (200 null).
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

    let (st, _, hs_bytes) = send_http(addr, Method::GET, "/v1/engine/healthy-slots", None).await;
    assert_eq!(st, StatusCode::OK);
    let hs: serde_json::Value = serde_json::from_slice(&hs_bytes).expect("parse healthy slots");
    assert_eq!(hs["standalone_mode"], true);
    assert_eq!(hs["online"], false);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions",
        Some(serde_json::json!({
            "session_id": "w4a-desk",
            "model_id": "axon-default",
            "provider_id": "axon-local",
            "timestamp_ms": 1
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, dag_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/w4a-desk/plan/validate-dag",
        Some(serde_json::json!({
            "slices": [
                { "slice_id": "a", "title": "UI", "owned_files": ["ui/a.js"], "depends_on": [] },
                { "slice_id": "b", "title": "API", "owned_files": ["src/b.rs"], "depends_on": ["a"] }
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let dag: serde_json::Value = serde_json::from_slice(&dag_bytes).expect("parse dag");
    assert_eq!(dag["valid"], true);
    assert_eq!(dag["dag"]["waves"].as_array().map(Vec::len), Some(2));

    let (st, _, race_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/w4a-desk/race", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&race_bytes).trim(), "null");

    handle.shutdown();
}

#[tokio::test]
async fn harness_ergonomics_composer_scroll_and_workspace_files_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    assert!(
        crate::assets::JS_ASSET_PATHS.contains(&"/composer_ux.js"),
        "JS_ASSET_PATHS must include /composer_ux.js"
    );
    assert!(
        crate::assets::JS_ASSET_PATHS.contains(&"/companion_sidebar.js"),
        "JS_ASSET_PATHS must include /companion_sidebar.js"
    );

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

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
            assert!(!content.contains(cdn), "{path} references CDN {cdn}");
        }
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"composer-suggest-popover\"",
        "id=\"btn-scroll-bottom\"",
        "id=\"permission-quick-popover\"",
        "id=\"welcome-starters\"",
        "id=\"right-drawer-resizer\"",
        "id=\"btn-rail-refresh\"",
        "id=\"btn-brand-mode-studio\"",
        "id=\"btn-brand-mode-geek\"",
        "id=\"pending-approval-bar\"",
        "id=\"nav-chat\"",
        "id=\"nav-control\"",
        "data-stage-view=\"chat\"",
        "id=\"companion-sidebar\"",
        "id=\"companion-browser-frame\"",
        "id=\"companion-plugins-list\"",
        "id=\"companion-waiting-approvals\"",
        "/composer_ux.js",
        "/companion_sidebar.js",
        "Shift+Tab",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing ergonomics marker: {marker}"
        );
    }

    for marker in [
        "listWorkspaceFiles",
        "scrollStreamToBottom",
        "e.key === \"Tab\" && e.shiftKey",
        "isComposing",
        "recordPromptHistory",
        "saveSessionDraft",
        "restoreSessionDraft",
        "bindComposerUxEvents",
        "refreshClientAndPlugins",
        "scrollToLatestApproval",
        "toggleCompanionSidebar",
        "refreshCompanionWaiting",
        "adoptSessionMode",
        "soma.viewMode",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing ergonomics marker: {marker}"
        );
    }

    for marker in [
        ".composer-suggest",
        ".scroll-bottom-btn",
        ".permission-quick-popover",
        ".welcome-starters",
        ".drawer-resizer",
        ".feed-actions",
        ".right-drawer > :not(.drawer-resizer)",
        "--drawer-w",
        "container-name: stage",
        ".companion-sidebar",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing ergonomics class: {marker}"
        );
    }

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(ws.join("src")).expect("create src");
    std::fs::create_dir_all(ws.join(".git")).expect("create .git");
    std::fs::create_dir_all(ws.join("target")).expect("create target");
    std::fs::write(ws.join("src/hello.rs"), "fn main() {}\n").expect("write hello.rs");
    std::fs::write(ws.join(".git/hello_ignored.txt"), "skip").expect("write git ignored");
    std::fs::write(ws.join("target/hello_ignored.bin"), "skip").expect("write target ignored");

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

    let (st, _, body) =
        send_http(addr, Method::GET, "/desktop/workspace-files?q=hello", None).await;
    assert_eq!(st, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("parse workspace files");
    let files = json["files"].as_array().expect("files array");
    assert!(
        files
            .iter()
            .any(|f| f["path"].as_str() == Some("src/hello.rs")),
        "expected src/hello.rs in {files:?}"
    );
    assert!(
        files
            .iter()
            .all(|f| !f["path"].as_str().unwrap_or("").contains("ignored")),
        "ignored directories must be excluded: {files:?}"
    );

    // Official Axon Soma website fonts must be embedded locally with font/woff2 MIME type.
    for font_path in [
        "/fonts/ibm-plex-sans-latin.woff2",
        "/fonts/ibm-plex-mono-400-latin.woff2",
        "/fonts/ibm-plex-mono-700-latin.woff2",
    ] {
        let (st, ct, bytes) = send_http(addr, Method::GET, font_path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {font_path}");
        assert!(
            ct.contains("font/woff2"),
            "expected font/woff2 for {font_path}, got {ct}"
        );
        assert!(
            bytes.starts_with(b"wOF2"),
            "expected woff2 magic bytes for {font_path}"
        );
    }

    // Verify official website visual tokens and composer select overflow fix.
    for token in [
        "#f5f4f0",
        "#101013",
        "#e8521a",
        "#f06024",
        "IBM Plex Sans",
        "IBM Plex Mono",
        "width: auto;",
    ] {
        assert!(
            css.contains(token),
            "styles.css missing official Soma site token: {token}"
        );
    }

    handle.shutdown();
}
