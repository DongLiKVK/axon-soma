#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use axon_budget::BudgetLimits;
use http::header::CONTENT_TYPE;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    BridgeConfig, BridgeServerConfig, BridgeServerHandle, ExtensionHealth, ExtensionRegistry,
    InstallExtensionRequest, SessionBridge, UiSlotTarget, start_bridge_server,
};
use tempfile::{TempDir, tempdir};

fn read_fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("extensions")
        .join(name);
    let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {name}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {name}: {e}"))
}

async fn spawn_test_server() -> (TempDir, BridgeServerHandle) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace");
    let bridge = Arc::new(
        SessionBridge::open_without_env_discovery(BridgeConfig {
            data_dir,
            workspace_root: Some(ws_dir),
            gateway: None,
            engine: None,
            budget_limits: BudgetLimits::default(),
        })
        .expect("open bridge"),
    );
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start bridge server");
    (tmp, handle)
}

async fn http_json(
    base_url: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let url: url::Url = format!("{base_url}{path}").parse().expect("url");
    let host = url.host_str().unwrap_or("127.0.0.1");
    let port = url.port().unwrap_or(80);
    let stream = tokio::net::TcpStream::connect((host, port))
        .await
        .expect("connect");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let payload = body.map(|b| Bytes::from(b.to_string())).unwrap_or_default();
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", format!("{host}:{port}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(payload))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[test]
fn registry_loads_v1_1_ui_slots_isolates_xss_and_keeps_v1_compat() {
    let tmp = tempdir().expect("tempdir");
    let mut reg = ExtensionRegistry::open(tmp.path().join("extensions")).expect("open registry");
    let e0 = reg.overview().slot_epoch;

    let valid_v1_1 = read_fixture("valid_v1_1_ui_slots.json");
    let installed = reg
        .install(InstallExtensionRequest {
            manifest: valid_v1_1,
            enable: true,
            timestamp_ms: 100,
        })
        .expect("install v1.1");
    assert_eq!(installed.health, ExtensionHealth::Active);
    assert_eq!(installed.ui_slots_count, 3);

    let bad_xss = read_fixture("invalid_ui_slot_injection.json");
    let isolated = reg
        .install(InstallExtensionRequest {
            manifest: bad_xss,
            enable: true,
            timestamp_ms: 101,
        })
        .expect("isolate xss");
    assert_eq!(isolated.health, ExtensionHealth::Degraded);
    assert!(!isolated.enabled);
    assert!(
        isolated
            .diagnostic
            .as_deref()
            .unwrap_or("")
            .contains("<script")
    );

    let legacy_v1 = read_fixture("valid_minimal_v1.json");
    let legacy = reg
        .install(InstallExtensionRequest {
            manifest: legacy_v1,
            enable: true,
            timestamp_ms: 102,
        })
        .expect("install legacy v1");
    assert_eq!(legacy.health, ExtensionHealth::Active);
    assert_eq!(legacy.ui_slots_count, 0);

    let ov = reg.overview();
    assert!(ov.slot_epoch > e0);
    assert!(ov.supported_capabilities.iter().any(|c| c == "ui.slots.v1"));
    assert_eq!(ov.active_ui_slots.len(), 3);
    assert_eq!(
        ov.active_ui_slots[0].slot.target,
        UiSlotTarget::ComposerAction
    );
    assert_eq!(
        ov.active_ui_slots[1].slot.target,
        UiSlotTarget::CompanionCard
    );
    assert_eq!(
        ov.active_ui_slots[2].slot.target,
        UiSlotTarget::SettingsSection
    );

    // Deterministic ordering across extensions: lower order first, then extension_id, then slot.id.
    let second = json!({
        "manifest_version": 1,
        "id": "alpha-slots",
        "name": "Alpha Slots",
        "version": "1.0.0",
        "required_capabilities": ["ui.slots.v1"],
        "ui_slots": [
            {
                "id": "z-slot",
                "target": "composer.action",
                "title": "Alpha First",
                "order": 10,
                "slash_command": "/alpha"
            }
        ]
    });
    reg.install(InstallExtensionRequest {
        manifest: second,
        enable: true,
        timestamp_ms: 103,
    })
    .expect("install alpha");
    let ov2 = reg.overview();
    assert_eq!(ov2.active_ui_slots.len(), 4);
    assert_eq!(ov2.active_ui_slots[0].extension_id, "alpha-slots");
    assert_eq!(
        ov2.active_ui_slots[1].extension_id,
        "review-workbench-slots"
    );
    assert!(ov2.slot_epoch > ov.slot_epoch);
}

#[tokio::test]
async fn http_extensions_routes_project_slots_and_bump_epoch_monotonically() {
    let (_tmp, handle) = spawn_test_server().await;
    let base = handle.base_url().to_string();

    let (st0, ov0) = http_json(&base, Method::GET, "/v1/extensions", None).await;
    assert_eq!(st0, StatusCode::OK);
    let epoch0 = ov0["slot_epoch"].as_u64().expect("slot_epoch");
    assert!(
        ov0["active_ui_slots"].is_null()
            || ov0["active_ui_slots"].as_array().is_some_and(Vec::is_empty)
    );

    let valid_v1_1 = read_fixture("valid_v1_1_ui_slots.json");
    let (st_inst, rec) = http_json(
        &base,
        Method::POST,
        "/v1/extensions/install",
        Some(json!({ "manifest": valid_v1_1, "enable": true, "timestamp_ms": 200 })),
    )
    .await;
    assert_eq!(st_inst, StatusCode::CREATED);
    assert_eq!(rec["health"], "active");
    assert_eq!(rec["ui_slots_count"], 3);

    // Fault isolation over HTTP: XSS injection fixture must degrade without affecting healthy slots.
    let bad_xss = read_fixture("invalid_ui_slot_injection.json");
    let (st_bad, bad_rec) = http_json(
        &base,
        Method::POST,
        "/v1/extensions/install",
        Some(json!({ "manifest": bad_xss, "enable": true, "timestamp_ms": 201 })),
    )
    .await;
    assert_eq!(st_bad, StatusCode::CREATED);
    assert_eq!(bad_rec["health"], "degraded");

    let (st1, ov1) = http_json(&base, Method::GET, "/v1/extensions", None).await;
    assert_eq!(st1, StatusCode::OK);
    let epoch1 = ov1["slot_epoch"].as_u64().expect("epoch1");
    assert!(epoch1 > epoch0);
    assert_eq!(ov1["active_ui_slots"].as_array().unwrap().len(), 3);

    // Toggle off removes active slots and bumps slot_epoch.
    let (st_off, off_rec) = http_json(
        &base,
        Method::POST,
        "/v1/extensions/review-workbench-slots/toggle",
        Some(json!({ "enabled": false, "timestamp_ms": 202 })),
    )
    .await;
    assert_eq!(st_off, StatusCode::OK);
    assert_eq!(off_rec["enabled"], false);

    let (_st2, ov2) = http_json(&base, Method::GET, "/v1/extensions", None).await;
    let epoch2 = ov2["slot_epoch"].as_u64().expect("epoch2");
    assert!(epoch2 > epoch1);
    assert!(
        ov2["active_ui_slots"].is_null() || ov2["active_ui_slots"].as_array().unwrap().is_empty()
    );

    // Toggle back on restores slots and bumps slot_epoch monotonically.
    let (st_on, on_rec) = http_json(
        &base,
        Method::POST,
        "/v1/extensions/review-workbench-slots/toggle",
        Some(json!({ "enabled": true, "timestamp_ms": 203 })),
    )
    .await;
    assert_eq!(st_on, StatusCode::OK);
    assert_eq!(on_rec["enabled"], true);

    let (_st3, ov3) = http_json(&base, Method::GET, "/v1/extensions", None).await;
    let epoch3 = ov3["slot_epoch"].as_u64().expect("epoch3");
    assert!(epoch3 > epoch2);
    assert_eq!(ov3["active_ui_slots"].as_array().unwrap().len(), 3);

    handle.shutdown();
}

fn sample_slot(
    id: &str,
    target: soma_core::UiSlotTarget,
    order: i32,
) -> soma_core::ExtensionUiSlotV1 {
    soma_core::ExtensionUiSlotV1 {
        id: id.into(),
        target,
        title: "Quick Action".into(),
        description: String::new(),
        order,
        composer_template: Some("Review this diff".into()),
        slash_command: Some("/review".into()),
        badge: Some("v1.1".into()),
        items: Vec::new(),
        fields: Vec::new(),
    }
}

#[test]
fn validates_and_orders_slots() {
    use soma_core::{UiSlotTarget, collect_active_ui_slots, validate_ui_slots};
    let s1 = sample_slot("beta", UiSlotTarget::ComposerAction, 20);
    let s2 = sample_slot("alpha", UiSlotTarget::CompanionCard, 10);
    let pair = [s1, s2.clone()];
    let single = [s2];
    assert!(validate_ui_slots(&pair).is_ok());
    let sorted = collect_active_ui_slots([("ext-b", "B", &single[..]), ("ext-a", "A", &pair)]);
    let keys: Vec<_> = sorted
        .iter()
        .map(|v| (v.slot.order, v.extension_id.as_str(), v.slot.id.as_str()))
        .collect();
    assert_eq!(
        keys,
        vec![
            (10, "ext-a", "alpha"),
            (10, "ext-b", "alpha"),
            (20, "ext-a", "beta")
        ]
    );
}

#[test]
fn rejects_invalid_and_xss_slots() {
    use soma_core::{
        ExtensionHealth, MAX_UI_SLOTS_PER_EXTENSION, UiSlotFieldKind, UiSlotSettingField,
        UiSlotTarget, validate_ui_slots,
    };
    let mut r = sample_slot("core", UiSlotTarget::ComposerAction, 0);
    assert_eq!(
        validate_ui_slots(std::slice::from_ref(&r)).unwrap_err().0,
        ExtensionHealth::Degraded
    );
    r.id = "bad..id".into();
    assert!(validate_ui_slots(&[r]).is_err());
    let d = sample_slot("same", UiSlotTarget::ComposerAction, 0);
    assert!(validate_ui_slots(&[d.clone(), d]).is_err());
    for p in ["<script>x</script>", "javascript:void(0)", "<svg onload=x>"] {
        let mut x = sample_slot("xss", UiSlotTarget::ComposerAction, 0);
        x.description = p.into();
        assert!(validate_ui_slots(&[x]).is_err(), "{p}");
    }
    let mut cmd = sample_slot("cmd", UiSlotTarget::ComposerAction, 0);
    cmd.slash_command = Some("review".into());
    assert!(validate_ui_slots(&[cmd]).is_err());
    let mut sel = sample_slot("cfg", UiSlotTarget::SettingsSection, 0);
    sel.fields.push(UiSlotSettingField {
        key: "mode".into(),
        label: "Mode".into(),
        kind: UiSlotFieldKind::Select,
        default_value: None,
        options: Vec::new(),
    });
    assert!(validate_ui_slots(&[sel]).is_err());
    let many: Vec<_> = (0..=MAX_UI_SLOTS_PER_EXTENSION)
        .map(|i| sample_slot(&format!("s{i}"), UiSlotTarget::ComposerAction, i as i32))
        .collect();
    assert!(validate_ui_slots(&many).is_err());
}
