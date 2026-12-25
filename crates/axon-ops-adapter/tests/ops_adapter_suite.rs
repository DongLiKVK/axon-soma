use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axon_ops_adapter::{
    CapabilityProbe, DisabledOpsProvider, ExecutorPolicy, LoadedToolSchema, MockOpsProvider,
    OPS_PROTOCOL_VERSION, OpsCapabilities, OpsError, OpsJsonRpcRequest, OpsProcessSpec,
    OpsProviderRegistry, OpsTransportKind, ResultHandle, ResultStore, RuleBasedExecutorPolicy,
    SchemaLoader, ToolDirectory, ToolDirectoryEntry, reject_legacy_ops_api,
};
use axon_protocol::{ExecDecision, ProtocolVersion, ToolAccessMode, ToolCallRequest, ToolSchema};
use parking_lot::RwLock;
use serde_json::json;

fn make_schema(name: &str, mode: ToolAccessMode, description: &str) -> ToolSchema {
    ToolSchema {
        name: name.to_string(),
        description: description.to_string(),
        access_mode: mode,
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Target workspace relative path" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000 }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
        idempotent: mode == ToolAccessMode::ReadOnly,
    }
}

fn make_call(call_id: &str, tool_name: &str, mode: ToolAccessMode) -> ToolCallRequest {
    ToolCallRequest {
        call_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        arguments: json!({"path": "src/lib.rs"}),
        access_mode: mode,
        timeout_ms: Some(5_000),
    }
}

/// Custom replacement provider verifying external-process contract & hot-swap replaceability.
#[derive(Debug)]
struct CustomReplacementProvider {
    spec: OpsProcessSpec,
    store: RwLock<HashMap<String, String>>,
}

impl CustomReplacementProvider {
    fn new() -> Self {
        let mut env = BTreeMap::new();
        env.insert("AXON_OPS_MODE".to_string(), "offline-stub".to_string());
        Self {
            spec: OpsProcessSpec {
                executable: "custom-ops-backend".to_string(),
                args: vec!["--stdio".to_string()],
                working_dir: None,
                env,
                timeout_ms: 10_000,
            },
            store: RwLock::new(HashMap::new()),
        }
    }
}

impl ToolDirectory for CustomReplacementProvider {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Ok(vec![ToolDirectoryEntry {
            name: "custom_inspect".to_string(),
            summary: format!("external provider via {}", self.spec.executable),
            access_mode: ToolAccessMode::ReadOnly,
            tags: vec!["custom".to_string()],
        }])
    }

    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let q = query.to_ascii_lowercase();
        Ok(self
            .list_directory()?
            .into_iter()
            .filter(|e| e.name.contains(&q) || e.summary.to_ascii_lowercase().contains(&q))
            .collect())
    }
}

impl SchemaLoader for CustomReplacementProvider {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            reject_legacy_ops_api(name)?;
            if name != "custom_inspect" {
                return Err(OpsError::UnknownTool(name.clone()));
            }
            out.push(LoadedToolSchema::from_schema(make_schema(
                "custom_inspect",
                ToolAccessMode::ReadOnly,
                "custom replacement tool",
            ))?);
        }
        Ok(out)
    }
}

impl ResultStore for CustomReplacementProvider {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError> {
        let id = format!("custom_{}", payload.len());
        let handle = ResultHandle {
            id: id.clone(),
            byte_len: payload.len(),
            sha256: "0".repeat(64),
        };
        self.store.write().insert(id, payload);
        Ok(handle)
    }

    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError> {
        let store = self.store.read();
        let data = store
            .get(&handle.id)
            .ok_or_else(|| OpsError::ResultNotFound(handle.id.clone()))?;
        let end = offset.saturating_add(limit).min(data.len());
        if offset >= data.len() {
            return Ok(String::new());
        }
        Ok(data[offset..end].to_string())
    }

    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError> {
        self.read_range(handle, 0, max_bytes)
    }
}

impl CapabilityProbe for CustomReplacementProvider {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: "custom-replacement".to_string(),
            transport: OpsTransportKind::ExternalProcessStdio,
            protocol_version: ProtocolVersion::new(1, 2, 0),
            supports_result_offload: true,
            max_concurrency: 2,
        })
    }
}

impl ExecutorPolicy for CustomReplacementProvider {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        RuleBasedExecutorPolicy::default().evaluate(call)
    }
}

#[test]
fn capability_probe_reports_transport_and_version() {
    let expected = ProtocolVersion::parse(OPS_PROTOCOL_VERSION).expect("valid const");

    // Mock provider reports InProcessMock transport and overridden protocol version.
    let minor_ahead =
        MockOpsProvider::new("minor-ahead").with_protocol_version(ProtocolVersion::new(1, 4, 2));
    let caps = minor_ahead.probe_capabilities().expect("probe succeeds");
    assert_eq!(caps.provider_name, "minor-ahead");
    assert_eq!(caps.protocol_version, ProtocolVersion::new(1, 4, 2));
    assert_eq!(caps.transport, OpsTransportKind::InProcessMock);
    assert!(caps.supports_result_offload);
    assert!(caps.max_concurrency >= 1);
    assert_eq!(
        ProtocolVersion::negotiate(expected, caps.protocol_version).expect("compatible minor"),
        expected
    );

    // Custom replacement reports ExternalProcessStdio transport and its advertised version.
    let custom = CustomReplacementProvider::new();
    let custom_caps = custom.probe_capabilities().expect("custom probe");
    assert_eq!(
        custom_caps.transport,
        OpsTransportKind::ExternalProcessStdio
    );
    assert_eq!(custom_caps.protocol_version, ProtocolVersion::new(1, 2, 0));
    assert!(custom_caps.supports_result_offload);
    assert_eq!(custom_caps.max_concurrency, 2);

    // Disabled provider advertises Disabled transport with zero concurrency.
    let disabled = DisabledOpsProvider;
    let disabled_caps = disabled.probe_capabilities().expect("disabled probe");
    assert_eq!(disabled_caps.transport, OpsTransportKind::Disabled);
    assert_eq!(disabled_caps.protocol_version, ProtocolVersion::CURRENT);
    assert!(!disabled_caps.supports_result_offload);
    assert_eq!(disabled_caps.max_concurrency, 0);

    // LocalWorkspace transport variant is distinct from mock/disabled/stdio.
    assert_ne!(
        OpsTransportKind::LocalWorkspace,
        OpsTransportKind::InProcessMock
    );
    assert_ne!(OpsTransportKind::LocalWorkspace, OpsTransportKind::Disabled);
    assert_ne!(
        OpsTransportKind::LocalWorkspace,
        OpsTransportKind::ExternalProcessStdio
    );
}

#[test]
fn provider_registry_hot_swap_mock_custom_and_disabled() {
    let mock = Arc::new(MockOpsProvider::new("mock-primary"));
    mock.register_tool(
        make_schema("read_file", ToolAccessMode::ReadOnly, "Read file"),
        vec!["fs".to_string()],
        "mock-content",
    )
    .expect("register mock tool");

    let custom = Arc::new(CustomReplacementProvider::new());
    let registry = OpsProviderRegistry::default();
    assert_eq!(registry.active_name(), "disabled");
    assert_eq!(
        registry.active().list_directory(),
        Err(OpsError::ProviderDisabled)
    );

    registry.register("mock", mock);
    registry.register("custom", custom);
    assert_eq!(
        registry.list_providers(),
        vec!["custom", "disabled", "mock"]
    );

    // disabled -> mock
    assert_eq!(registry.hot_swap("mock").expect("swap to mock"), "disabled");
    assert_eq!(registry.active_name(), "mock");
    assert_eq!(
        registry
            .active()
            .probe_capabilities()
            .expect("caps")
            .transport,
        OpsTransportKind::InProcessMock
    );
    assert_eq!(
        registry.active().list_directory().expect("dir")[0].name,
        "read_file"
    );

    // mock -> custom replacement
    assert_eq!(registry.hot_swap("custom").expect("swap to custom"), "mock");
    assert_eq!(registry.active_name(), "custom");
    assert_eq!(
        registry
            .active()
            .probe_capabilities()
            .expect("caps")
            .transport,
        OpsTransportKind::ExternalProcessStdio
    );
    assert_eq!(
        registry.active().list_directory().expect("dir")[0].name,
        "custom_inspect"
    );

    // custom -> disabled
    assert_eq!(
        registry.hot_swap("disabled").expect("swap to disabled"),
        "custom"
    );
    assert_eq!(registry.active_name(), "disabled");
    assert_eq!(
        registry.active().list_directory(),
        Err(OpsError::ProviderDisabled)
    );

    // Unknown provider name leaves active provider unchanged.
    assert!(matches!(
        registry.hot_swap("nonexistent"),
        Err(OpsError::UnknownTool(_))
    ));
    assert_eq!(registry.active_name(), "disabled");
}

#[test]
fn negative_legacy_api_rejection_across_all_surfaces() {
    let forbidden = [
        "FastCtx",
        "fastctx",
        "background",
        "ops_job_start",
        "ops_job_status",
    ];
    let mock = MockOpsProvider::new("legacy-guard");
    let policy = RuleBasedExecutorPolicy::default();

    for name in forbidden {
        // 1. Direct guard helper.
        assert_eq!(
            reject_legacy_ops_api(name),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "direct guard failed for {name}"
        );

        // 2. Tool registration & LoadedToolSchema surface.
        let schema = make_schema(name, ToolAccessMode::ReadOnly, "forbidden legacy tool");
        assert_eq!(
            LoadedToolSchema::from_schema(schema.clone()),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "LoadedToolSchema failed for {name}"
        );
        assert_eq!(
            mock.register_tool(schema, vec!["legacy".to_string()], "nope"),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "register_tool failed for {name}"
        );

        // 3. SchemaLoader surface.
        assert_eq!(
            mock.load_schemas(&[name.to_string()]),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "load_schemas failed for {name}"
        );

        // 4. JSON-RPC method and nested tool_name surfaces.
        assert_eq!(
            OpsJsonRpcRequest::new(json!(1), name, json!({})),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "JSON-RPC method failed for {name}"
        );
        assert_eq!(
            OpsJsonRpcRequest::new(json!(2), "tools.call", json!({"tool_name": name})),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "JSON-RPC nested tool_name failed for {name}"
        );
        let raw_req = OpsJsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(3),
            method: "tools.call".to_string(),
            params: json!({"tool_name": name}),
        };
        assert_eq!(
            raw_req.validate(),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "JSON-RPC validate failed for {name}"
        );

        // 5. ExecutorPolicy denies legacy tools.
        assert!(matches!(
            policy.evaluate(&make_call("c-pol", name, ToolAccessMode::ReadOnly)),
            ExecDecision::Deny { reason } if reason.contains("forbidden legacy ops API")
        ));
    }
}

#[test]
fn executor_policy_allow_prompt_user_and_deny() {
    let mut policy = RuleBasedExecutorPolicy::default();
    policy.deny_tools.insert("delete_repo".to_string());
    policy.allow_tools.insert("delete_repo".to_string()); // deny takes precedence over allow
    policy.allow_tools.insert("format_file".to_string());

    // Read-only allowed by default.
    assert!(matches!(
        policy.evaluate(&make_call("c1", "read_file", ToolAccessMode::ReadOnly)),
        ExecDecision::Allow { .. }
    ));

    // Mutating tool explicitly allow-listed -> Allow.
    assert!(matches!(
        policy.evaluate(&make_call("c2", "format_file", ToolAccessMode::Mutating)),
        ExecDecision::Allow { .. }
    ));

    // Unlisted mutating tool with prompt_on_mutating=true -> PromptUser.
    assert!(matches!(
        policy.evaluate(&make_call("c3", "write_file", ToolAccessMode::Mutating)),
        ExecDecision::PromptUser { .. }
    ));

    // Explicitly denied tool -> Deny (even if also in allow_tools).
    assert!(matches!(
        policy.evaluate(&make_call("c4", "delete_repo", ToolAccessMode::Mutating)),
        ExecDecision::Deny { .. }
    ));

    // With prompt_on_mutating=false, unlisted mutating tool is allowed.
    let permissive = RuleBasedExecutorPolicy {
        prompt_on_mutating: false,
        ..RuleBasedExecutorPolicy::default()
    };
    assert!(matches!(
        permissive.evaluate(&make_call("c5", "write_file", ToolAccessMode::Mutating)),
        ExecDecision::Allow { .. }
    ));
}

#[test]
fn result_store_range_read_and_utf8_byte_budget_preview() {
    let mock = MockOpsProvider::new("store-test");

    // ASCII range reads & exact preview.
    let ascii = "abcdefghijklmnopqrstuvwxyz0123456789".to_string();
    let handle = mock.put(ascii.clone()).expect("put ascii");
    assert_eq!(handle.byte_len, ascii.len());
    assert_eq!(handle.sha256.len(), 64);
    assert_eq!(mock.preview(&handle, 10).expect("preview"), "abcdefghij");
    assert_eq!(
        mock.read_range(&handle, 10, 6).expect("middle slice"),
        "klmnop"
    );
    assert_eq!(
        mock.read_range(&handle, 30, 50).expect("tail slice"),
        "456789"
    );
    assert_eq!(mock.read_range(&handle, 100, 10).expect("oob offset"), "");
    assert_eq!(mock.read_range(&handle, 0, 0).expect("zero limit"), "");

    // Multi-byte UTF-8 boundary safety: each CJK char is 3 bytes, emoji is 4 bytes.
    let utf8_payload = "你好世界🚀Axon测试".to_string();
    let utf8_handle = mock.put(utf8_payload).expect("put utf8");
    let preview_5 = mock.preview(&utf8_handle, 5).expect("utf8 preview 5");
    assert_eq!(preview_5, "你"); // 3 bytes <= 5, next char ends at 6
    assert!(preview_5.len() <= 5);

    let preview_14 = mock.preview(&utf8_handle, 14).expect("utf8 preview 14");
    assert_eq!(preview_14, "你好世界"); // 12 bytes, emoji spans 12..16
    assert!(preview_14.len() <= 14);

    // Offset inside a multi-byte char floors cleanly to a valid char boundary.
    let slice = mock.read_range(&utf8_handle, 4, 8).expect("utf8 range");
    assert_eq!(slice, "好世界");

    // Unknown handle rejected cleanly.
    let missing = ResultHandle {
        id: "res_missing".to_string(),
        byte_len: 10,
        sha256: "f".repeat(64),
    };
    assert_eq!(
        mock.preview(&missing, 8),
        Err(OpsError::ResultNotFound("res_missing".to_string()))
    );
}
