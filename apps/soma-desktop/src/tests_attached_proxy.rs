use super::*;

#[tokio::test]
async fn embedded_mode_full_roundtrip_and_sse() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: Some("http://127.0.0.1:4771".to_string()),
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start server");
    let addr = handle.addr();

    let (st, _, meta_bytes) = send_http(addr, Method::GET, "/desktop/meta", None).await;
    assert_eq!(st, StatusCode::OK);
    let meta: DesktopMeta = serde_json::from_slice(&meta_bytes).expect("parse meta");
    assert_eq!(meta.mode, "embedded");
    assert_eq!(meta.license, "LicenseRef-MITNC-1.1");
    assert_eq!(meta.bridge_url, handle.base_url());

    let (st, _, health_bytes) = send_http(addr, Method::GET, "/health", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&health_bytes).contains("\"ok\":true"));

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "demo-1".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let attach = serde_json::to_value(AttachClientRequest {
        client_id: "desktop-test".to_string(),
        surface: ViewMode::Studio,
        attached_at_ms: 101,
        switch_view_mode: true,
    })
    .expect("serialize attach");
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/demo-1/attach",
        Some(attach),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let sse_task = tokio::spawn(spawn_sse_and_read_first_event(addr, "demo-1"));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let switch = serde_json::to_value(SwitchViewModeRequest {
        view_mode: ViewMode::GeekTui,
    })
    .expect("serialize switch");
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/demo-1/view-mode",
        Some(switch),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let sse_chunk = sse_task.await.expect("sse task");
    assert!(sse_chunk.contains("event: bridge"));
    assert!(sse_chunk.contains("geek_tui"));

    let turn = serde_json::to_value(SubmitTurnRequest {
        content: "hello studio".to_string(),
        requested_tool_names: Vec::new(),
        memory_query: None,
        dry_run: true,
        stream: false,
        timestamp_ms: 105,
        max_tool_rounds: None,
        attachment_ids: Vec::new(),
    })
    .expect("serialize turn");
    let (st, _, turn_bytes) =
        send_http(addr, Method::POST, "/v1/sessions/demo-1/turns", Some(turn)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&turn_bytes).contains("prefix_sha256"));

    let mem_write = serde_json::to_value(WriteMemoryRequest {
        entry_id: "m1".to_string(),
        topic: "arch".to_string(),
        scope: MemoryScope::Project,
        content: "dual mode studio and geek tui".to_string(),
        source: "test".to_string(),
        session_id: Some("demo-1".to_string()),
        recorded_at_ms: 110,
        trust_tier: TrustTier::User,
        verified: true,
        tags: vec!["ui".to_string()],
    })
    .expect("serialize mem write");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/memory", Some(mem_write)).await;
    assert_eq!(st, StatusCode::CREATED);

    let recall = serde_json::to_value(MemoryQuery {
        query: "geek".to_string(),
        scope: None,
        tags: Vec::new(),
        min_trust: None,
        include_superseded: false,
        limit: 5,
        max_total_bytes: None,
    })
    .expect("serialize recall");
    let (st, _, recall_bytes) =
        send_http(addr, Method::POST, "/v1/memory/recall", Some(recall)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&recall_bytes).contains("m1"));

    let (st, _, audit_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/demo-1/audit", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&audit_bytes).contains("export_sha256"));

    let (st, _, gw_bytes) = send_http(addr, Method::GET, "/v1/gateway", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&gw_bytes).contains("\"configured\":false"));

    let (st, _, rec_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/demo-1/records?limit=10",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&rec_bytes).contains("\"records\""));

    let (st, _, tools_bytes) = send_http(addr, Method::GET, "/v1/tools", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&tools_bytes).contains("write_file"));

    let write_req = serde_json::json!({
        "tool_name": "write_file",
        "arguments": { "path": "ui_test.txt", "content": "hello approval\n" },
        "timestamp_ms": 200
    });
    let (st, _, invoke_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/demo-1/tools/invoke",
        Some(write_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let invoke_json: serde_json::Value = serde_json::from_slice(&invoke_bytes).unwrap();
    assert_eq!(invoke_json["status"], "approval_required");
    let appr_id = invoke_json["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        invoke_json["unified_diff"]
            .as_str()
            .unwrap()
            .contains("+hello approval")
    );

    let resolve_req = serde_json::json!({
        "approve": true,
        "timestamp_ms": 201
    });
    let (st, _, res_bytes) = send_http(
        addr,
        Method::POST,
        &format!("/v1/sessions/demo-1/approvals/{appr_id}"),
        Some(resolve_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&res_bytes).contains("\"status\":\"executed\""));
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("ui_test.txt")).unwrap(),
        "hello approval\n"
    );

    handle.shutdown();
}

#[tokio::test]
async fn attached_mode_proxies_rest_and_streaming_sse() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let upstream = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start upstream bridge");

    let upstream_url = Url::parse(&upstream.base_url()).expect("parse upstream url");
    let desktop = start_desktop_server(
        DesktopBackend::Attached {
            bridge_url: upstream_url,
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
    let addr = desktop.addr();

    let (st, _, meta_bytes) = send_http(addr, Method::GET, "/desktop/meta", None).await;
    assert_eq!(st, StatusCode::OK);
    let meta: DesktopMeta = serde_json::from_slice(&meta_bytes).expect("meta");
    assert_eq!(meta.mode, "attached");
    assert_eq!(meta.bridge_url, upstream.base_url());

    let (st, _, health_bytes) = send_http(addr, Method::GET, "/health", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&health_bytes).contains("axon-soma"));

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "proxy-1".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 200,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let sse_task = tokio::spawn(spawn_sse_and_read_first_event(addr, "proxy-1"));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let switch = serde_json::to_value(SwitchViewModeRequest {
        view_mode: ViewMode::NativeTui,
    })
    .expect("serialize switch");
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/proxy-1/view-mode",
        Some(switch),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let sse_chunk = sse_task.await.expect("proxied SSE task");
    assert!(sse_chunk.contains("event: bridge"));
    assert!(sse_chunk.contains("native_tui"));

    let (st, _, gw_bytes) = send_http(addr, Method::GET, "/v1/gateway", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&gw_bytes).contains("\"configured\":false"));

    let (st, _, rec_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/proxy-1/records?limit=5",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&rec_bytes).contains("\"records\""));

    desktop.shutdown();
    upstream.shutdown();
}

#[tokio::test]
async fn standalone_engine_overview_and_redacted_diagnostics_endpoints() {
    let tmp = TempDir::new().expect("tempdir");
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
    .expect("start desktop");
    let addr = handle.addr();

    // 1. Standalone engine overview always returns HTTP 200 without red error
    let (st, _, ov_bytes) = send_http(addr, Method::GET, "/desktop/engine-overview", None).await;
    assert_eq!(st, StatusCode::OK);
    let ov: serde_json::Value = serde_json::from_slice(&ov_bytes).expect("parse overview");
    assert_eq!(ov["available"], false);
    assert_eq!(ov["mode"], "standalone");
    assert_eq!(ov["label"], crate::STANDALONE_POOL_LABEL);
    bridge.set_require_axon_engine_for_subagents(true);
    let (st_ao, _, ov_ao_bytes) =
        send_http(addr, Method::GET, "/desktop/engine-overview", None).await;
    assert_eq!(st_ao, StatusCode::OK);
    let ov_ao: serde_json::Value = serde_json::from_slice(&ov_ao_bytes).expect("parse overview ao");
    assert_eq!(ov_ao["require_axon_engine_for_subagents"], true);
    let (st_m, _, m_bytes) = send_http(addr, Method::GET, "/v1/engine/missions", None).await;
    assert_eq!(st_m, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&m_bytes).expect("parse missions"),
        serde_json::json!([])
    );

    // 2. Configure gateway with a private IP + secret token to verify diagnostics redaction
    let fake_key = format!("{}{}", concat!("sk", "-"), "secret1234567890abcdef");
    let lan_ip = std::net::Ipv4Addr::new(192, 168, 1, 25);
    let _ = bridge
        .configure_gateway(soma_core::ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("custom".to_string()),
            endpoint_url: Some(format!("http://{lan_ip}:8000/v1?api_key=leakme")),
            default_model: Some("local-model".to_string()),
            api_format: soma_core::GatewayApiFormat::OpenaiCompat,
            api_key: Some(fake_key.clone()),
            api_key_env: None,
            timeout_ms: Some(5_000),
            expected_provenance: None,
            reasoning_effort: None,
            thinking_budget_tokens: None,
        })
        .expect("configure gateway");

    let (st, _, diag_bytes) = send_http(addr, Method::GET, "/desktop/diagnostics", None).await;
    assert_eq!(st, StatusCode::OK);
    let diag_str = String::from_utf8_lossy(&diag_bytes);
    assert!(!diag_str.contains(&fake_key));
    assert!(!diag_str.contains(&lan_ip.to_string()));
    assert!(!diag_str.contains("leakme"));
    assert!(diag_str.contains("[REDACTED_PRIVATE_IP]"));

    // 3. Redaction helper tests (RFC1918, CGNAT, link-local IPv6, secrets, home paths)
    let ip_a = std::net::Ipv4Addr::new(10, 1, 2, 3);
    let ip_b = std::net::Ipv4Addr::new(172, 16, 4, 5);
    let ip_c = std::net::Ipv4Addr::new(192, 168, 0, 1);
    let ip_ll = std::net::Ipv4Addr::new(169, 254, 1, 2);
    let ip_cgnat = std::net::Ipv4Addr::new(100, 64, 1, 2);
    let ip_v6_ll = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    let raw = format!(
        "key={}{} g={}{} b=Bearer mytok123 ips={ip_a},{ip_b},{ip_c},{ip_ll},{ip_cgnat},{ip_v6_ll} home=C:\\Users\\Alice\\.soma /home/bob/app",
        concat!("sk", "-"),
        "abcd1234",
        concat!("AI", "za"),
        "SyFakeKey",
    );
    let cleaned = crate::redact_diagnostics_text(&raw);
    assert!(!cleaned.contains("abcd1234"));
    assert!(!cleaned.contains("SyFakeKey"));
    assert!(!cleaned.contains("mytok123"));
    assert!(!cleaned.contains(&ip_a.to_string()));
    assert!(!cleaned.contains(&ip_b.to_string()));
    assert!(!cleaned.contains(&ip_c.to_string()));
    assert!(!cleaned.contains(&ip_ll.to_string()));
    assert!(!cleaned.contains(&ip_cgnat.to_string()));
    assert!(!cleaned.contains(&ip_v6_ll.to_string()));
    assert!(!cleaned.contains("Alice"));
    assert!(!cleaned.contains("bob"));
    assert!(cleaned.contains("[REDACTED_SECRET]"));
    assert!(cleaned.contains("[REDACTED_PRIVATE_IP]"));

    // Public IP stays intact
    assert_eq!(crate::redact_diagnostics_text("dns=8.8.8.8"), "dns=8.8.8.8");

    handle.shutdown();
}

#[tokio::test]
async fn unreachable_engine_overview_returns_http_200_standalone() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let tmp = TempDir::new().expect("tempdir");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: Some(soma_core::AxonEngineConfig {
            base_url: format!("http://127.0.0.1:{closed_port}"),
            timeout_ms: 800,
            ..soma_core::AxonEngineConfig::default()
        }),
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge")
    .into_shared();
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: Some(format!("http://127.0.0.1:{closed_port}")),
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start desktop");
    let addr = handle.addr();

    let (st, _, ov_bytes) = send_http(addr, Method::GET, "/desktop/engine-overview", None).await;
    assert_eq!(st, StatusCode::OK);
    let ov: serde_json::Value = serde_json::from_slice(&ov_bytes).expect("parse overview");
    assert_eq!(ov["available"], false);
    assert_eq!(ov["mode"], "standalone");
    assert_eq!(ov["engine_configured"], true);

    handle.shutdown();
}

#[tokio::test]
async fn tui_view_mode_persists_across_session_switch_e2e() {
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

    for sid in ["tui-a", "tui-b"] {
        let create = serde_json::to_value(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 100,
        })
        .expect("serialize create");
        let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
        assert_eq!(st, StatusCode::CREATED);
    }

    let switch = serde_json::to_value(SwitchViewModeRequest {
        view_mode: ViewMode::GeekTui,
    })
    .expect("serialize switch");
    let (st, _, body) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/tui-a/view-mode",
        Some(switch),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let switched: serde_json::Value = serde_json::from_slice(&body).expect("parse switch");
    assert_eq!(switched["view_mode"].as_str(), Some("geek_tui"));

    let attach_b = serde_json::to_value(AttachClientRequest {
        client_id: "soma-desktop-ui".to_string(),
        surface: ViewMode::GeekTui,
        attached_at_ms: 105,
        switch_view_mode: true,
    })
    .expect("serialize attach_b");
    let (st, _, body) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/tui-b/attach",
        Some(attach_b),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let detail_b: serde_json::Value = serde_json::from_slice(&body).expect("parse detail_b");
    assert_eq!(detail_b["summary"]["view_mode"].as_str(), Some("geek_tui"));

    handle.shutdown();
}
