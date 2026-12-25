use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axon_ops_adapter::{
    BatchCallItem, BatchCallOutcome, BatchCallStatus, BatchExecutor, BatchOutcome, BatchRequest,
    CapabilityProbe, DisabledOpsProvider, ExecutorPolicy, LoadedToolSchema, MockOpsProvider,
    OPS_PROTOCOL_VERSION, OpsCapabilities, OpsError, OpsJsonRpcRequest, OpsProcessSpec,
    OpsProviderRegistry, OpsTransportKind, PINNED_DSH_OPS_COMMIT, PINNED_DSH_OPS_VERSION,
    PinnedCompatibilityReport, ResultHandle, ResultStore, RuleBasedExecutorPolicy, SchemaLoader,
    ToolDirectory, ToolDirectoryEntry, reject_legacy_ops_api,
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

impl BatchExecutor for CustomReplacementProvider {
    fn execute_batch(
        &self,
        req: BatchRequest,
        policy: &dyn ExecutorPolicy,
    ) -> Result<BatchOutcome, OpsError> {
        let mut execution_order = Vec::with_capacity(req.calls.len());
        let mut outcomes = Vec::with_capacity(req.calls.len());
        for item in req.calls {
            reject_legacy_ops_api(&item.call.tool_name)?;
            execution_order.push(item.call.call_id.clone());
            let decision = policy.evaluate(&item.call);
            match &decision {
                ExecDecision::Allow { .. } => outcomes.push(BatchCallOutcome {
                    call_id: item.call.call_id,
                    tool_name: item.call.tool_name,
                    status: BatchCallStatus::Succeeded,
                    decision,
                    inline_output: Some("custom-ok".to_string()),
                    offloaded_result: None,
                    error: None,
                }),
                ExecDecision::PromptUser { reason, .. } => outcomes.push(BatchCallOutcome {
                    call_id: item.call.call_id,
                    tool_name: item.call.tool_name,
                    status: BatchCallStatus::PromptRequired,
                    decision: decision.clone(),
                    inline_output: None,
                    offloaded_result: None,
                    error: Some(reason.clone()),
                }),
                ExecDecision::Deny { reason } => outcomes.push(BatchCallOutcome {
                    call_id: item.call.call_id,
                    tool_name: item.call.tool_name,
                    status: BatchCallStatus::Denied,
                    decision: decision.clone(),
                    inline_output: None,
                    offloaded_result: None,
                    error: Some(reason.clone()),
                }),
            }
        }
        Ok(BatchOutcome {
            batch_id: req.batch_id,
            execution_order,
            effective_max_concurrency: req.max_concurrency.min(2),
            outcomes,
        })
    }
}

impl CapabilityProbe for CustomReplacementProvider {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: "custom-replacement".to_string(),
            transport: OpsTransportKind::ExternalProcessStdio,
            protocol_version: ProtocolVersion::new(1, 2, 0),
            dsh_ops_version: PINNED_DSH_OPS_VERSION.to_string(),
            dsh_ops_commit: PINNED_DSH_OPS_COMMIT.to_string(),
            supports_batch: true,
            supports_result_offload: true,
            max_concurrency: 2,
        })
    }

    fn verify_pinned_compatibility(&self) -> Result<PinnedCompatibilityReport, OpsError> {
        let expected = ProtocolVersion::parse(OPS_PROTOCOL_VERSION).expect("valid const");
        let observed = ProtocolVersion::new(1, 2, 0);
        let negotiated = ProtocolVersion::negotiate(expected, observed).map_err(|_| {
            OpsError::IncompatibleProtocol {
                expected: expected.to_string(),
                actual: observed.to_string(),
            }
        })?;
        Ok(PinnedCompatibilityReport {
            compatible: true,
            negotiated_protocol: negotiated,
            expected_version: PINNED_DSH_OPS_VERSION.to_string(),
            observed_version: PINNED_DSH_OPS_VERSION.to_string(),
            expected_commit: PINNED_DSH_OPS_COMMIT.to_string(),
            observed_commit: PINNED_DSH_OPS_COMMIT.to_string(),
        })
    }
}

impl ExecutorPolicy for CustomReplacementProvider {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        RuleBasedExecutorPolicy::default().evaluate(call)
    }
}

#[test]
fn version_and_capability_negotiation_compatibility() {
    // Compatible newer minor version (1.4.2) negotiates cleanly down to 1.0.0.
    let minor_ahead = MockOpsProvider::new("minor-ahead").with_version_info(
        ProtocolVersion::new(1, 4, 2),
        PINNED_DSH_OPS_VERSION,
        PINNED_DSH_OPS_COMMIT,
    );
    let caps = minor_ahead.probe_capabilities().expect("probe succeeds");
    assert_eq!(caps.protocol_version, ProtocolVersion::new(1, 4, 2));
    assert_eq!(caps.transport, OpsTransportKind::InProcessMock);
    assert!(caps.supports_batch);
    assert!(caps.supports_result_offload);
    assert!(caps.max_concurrency >= 1);

    let report = minor_ahead
        .verify_pinned_compatibility()
        .expect("minor version ahead must be compatible");
    assert!(report.compatible);
    assert_eq!(report.negotiated_protocol, ProtocolVersion::new(1, 0, 0));

    // Incompatible major versions (0.9.0 and 2.0.0) must be rejected.
    for bad_ver in [ProtocolVersion::new(0, 9, 0), ProtocolVersion::new(2, 0, 0)] {
        let bad_provider = MockOpsProvider::new("bad-major").with_version_info(
            bad_ver,
            PINNED_DSH_OPS_VERSION,
            PINNED_DSH_OPS_COMMIT,
        );
        let err = bad_provider
            .verify_pinned_compatibility()
            .expect_err("major mismatch must fail");
        assert_eq!(
            err,
            OpsError::IncompatibleProtocol {
                expected: OPS_PROTOCOL_VERSION.to_string(),
                actual: bad_ver.to_string(),
            }
        );
    }

    // Disabled provider advertises Disabled transport and rejects compatibility verification.
    let disabled = DisabledOpsProvider;
    let disabled_caps = disabled.probe_capabilities().expect("disabled probe");
    assert_eq!(disabled_caps.transport, OpsTransportKind::Disabled);
    assert!(!disabled_caps.supports_batch);
    assert!(!disabled_caps.supports_result_offload);
    assert_eq!(disabled_caps.max_concurrency, 0);
    assert_eq!(
        disabled.verify_pinned_compatibility(),
        Err(OpsError::ProviderDisabled)
    );
}

#[test]
fn pinned_dsh_ops_pass_and_mismatch_rejection() {
    assert_eq!(PINNED_DSH_OPS_VERSION, "0.5.11");
    assert_eq!(
        PINNED_DSH_OPS_COMMIT,
        "cf918fdebcc257ce77e09c0170d4c78740a92540"
    );

    // Exact pinned version + commit passes.
    let pinned = MockOpsProvider::new("pinned-ok");
    let report = pinned
        .verify_pinned_compatibility()
        .expect("pinned dsh-ops must pass");
    assert!(report.compatible);
    assert_eq!(report.expected_version, "0.5.11");
    assert_eq!(report.observed_version, "0.5.11");
    assert_eq!(
        report.expected_commit,
        "cf918fdebcc257ce77e09c0170d4c78740a92540"
    );
    assert_eq!(report.observed_commit, report.expected_commit);

    // Semantic version mismatch rejected.
    let wrong_version = MockOpsProvider::new("wrong-ver").with_version_info(
        ProtocolVersion::CURRENT,
        "0.5.12",
        PINNED_DSH_OPS_COMMIT,
    );
    assert!(matches!(
        wrong_version.verify_pinned_compatibility(),
        Err(OpsError::PinnedVersionMismatch { expected, actual })
            if expected == format!("{PINNED_DSH_OPS_VERSION}@{PINNED_DSH_OPS_COMMIT}")
            && actual == format!("0.5.12@{PINNED_DSH_OPS_COMMIT}")
    ));

    // Commit hash mismatch rejected.
    let wrong_commit = MockOpsProvider::new("wrong-commit").with_version_info(
        ProtocolVersion::CURRENT,
        PINNED_DSH_OPS_VERSION,
        "0000000000000000000000000000000000000000",
    );
    assert!(matches!(
        wrong_commit.verify_pinned_compatibility(),
        Err(OpsError::PinnedVersionMismatch { expected, actual })
            if expected == format!("{PINNED_DSH_OPS_VERSION}@{PINNED_DSH_OPS_COMMIT}")
            && actual == "0.5.11@0000000000000000000000000000000000000000"
    ));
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
    assert!(
        registry
            .active()
            .verify_pinned_compatibility()
            .expect("custom compat")
            .compatible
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

        // 4. BatchExecutor surface.
        let batch = BatchRequest {
            batch_id: format!("batch-{name}"),
            max_concurrency: 1,
            inline_byte_budget: 256,
            calls: vec![BatchCallItem {
                call: make_call("c1", name, ToolAccessMode::ReadOnly),
                depends_on: vec![],
            }],
        };
        assert_eq!(
            mock.execute_batch(batch, &policy),
            Err(OpsError::LegacyApiForbidden(name.to_string())),
            "execute_batch failed for {name}"
        );

        // 5. JSON-RPC method and nested tool_name surfaces.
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

        // 6. ExecutorPolicy denies legacy tools.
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

    // Verify end-to-end enforcement inside BatchExecutor including dependency skip.
    let mock = MockOpsProvider::new("policy-batch");
    mock.register_tool(
        make_schema("read_file", ToolAccessMode::ReadOnly, "read"),
        vec![],
        "ok-read",
    )
    .expect("reg");
    mock.register_tool(
        make_schema("write_file", ToolAccessMode::Mutating, "write"),
        vec![],
        "ok-write",
    )
    .expect("reg");
    mock.register_tool(
        make_schema("delete_repo", ToolAccessMode::Mutating, "delete"),
        vec![],
        "never",
    )
    .expect("reg");

    let batch = BatchRequest {
        batch_id: "policy-b1".to_string(),
        max_concurrency: 2,
        inline_byte_budget: 128,
        calls: vec![
            BatchCallItem {
                call: make_call("c_allow", "read_file", ToolAccessMode::ReadOnly),
                depends_on: vec![],
            },
            BatchCallItem {
                call: make_call("c_prompt", "write_file", ToolAccessMode::Mutating),
                depends_on: vec!["c_allow".to_string()],
            },
            BatchCallItem {
                call: make_call("c_deny", "delete_repo", ToolAccessMode::Mutating),
                depends_on: vec![],
            },
            BatchCallItem {
                call: make_call("c_skip", "read_file", ToolAccessMode::ReadOnly),
                depends_on: vec!["c_deny".to_string()],
            },
        ],
    };

    let outcome = mock.execute_batch(batch, &policy).expect("batch runs");
    let by_id: HashMap<&str, &BatchCallOutcome> = outcome
        .outcomes
        .iter()
        .map(|o| (o.call_id.as_str(), o))
        .collect();
    assert_eq!(by_id["c_allow"].status, BatchCallStatus::Succeeded);
    assert_eq!(by_id["c_prompt"].status, BatchCallStatus::PromptRequired);
    assert_eq!(by_id["c_deny"].status, BatchCallStatus::Denied);
    assert_eq!(by_id["c_skip"].status, BatchCallStatus::SkippedDependency);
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

#[test]
fn offline_tool_efficiency_benchmark_vs_naive_sequential() {
    let mock = MockOpsProvider::new("bench-provider");
    let mut all_schemas = Vec::with_capacity(20);
    let large_output = "line=diagnostic_event status=ok module=axon_ops_adapter payload=deterministic_offline_record\n"
        .repeat(48); // 4,416 bytes per tool output

    for idx in 0..20 {
        let name = format!("tool_{idx:02}");
        let schema = ToolSchema {
            name: name.clone(),
            description: format!(
                "Deterministic offline benchmark tool {idx:02} for inspecting workspace module metadata and diagnostics"
            ),
            access_mode: ToolAccessMode::ReadOnly,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "description": "Relative path inside the isolated workspace to inspect"
                    },
                    "include_metadata": {
                        "type": "boolean",
                        "description": "Include structured SHA-256 checksums and dependency edges"
                    },
                    "max_entries": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Maximum records returned before pagination"
                    },
                    "filter_pattern": {
                        "type": "string",
                        "description": "Optional deterministic substring filter applied before formatting"
                    }
                },
                "required": ["workspace_path"],
                "additionalProperties": false
            }),
            idempotent: true,
        };
        mock.register_tool(
            schema.clone(),
            vec![
                if idx < 3 {
                    "target".to_string()
                } else {
                    "aux".to_string()
                },
                "bench".to_string(),
            ],
            large_output.clone(),
        )
        .expect("register benchmark tool");
        all_schemas.push(schema);
    }

    // --- Baseline: Naive sequential full-schema calls ---
    // 20 full schemas inline, 6 sequential tool turns, full outputs inline every turn.
    let naive_rounds: usize = 6;
    let naive_schema_bytes: usize = serde_json::to_vec(&all_schemas)
        .expect("serialize all schemas")
        .len();
    let naive_payload_bytes: usize = large_output.len() * naive_rounds;

    // --- Adapter: Progressive ToolDirectory + on-demand SchemaLoader + BatchExecutor/PTC + ResultStore previews ---
    // Round 1: progressive directory search + on-demand schema load for only the 3 target tools.
    let directory_hits = mock.search_tools("target").expect("directory search");
    assert_eq!(directory_hits.len(), 3);
    let target_names: Vec<String> = directory_hits.iter().map(|e| e.name.clone()).collect();
    let loaded_schemas = mock
        .load_schemas(&target_names)
        .expect("on-demand schema load");
    assert_eq!(loaded_schemas.len(), 3);

    // Round 2: single dependency-ordered batch executing all 6 calls with offload byte budget.
    let batch_calls: Vec<BatchCallItem> = (0..6)
        .map(|i| {
            let tool_name = &target_names[i % target_names.len()];
            let depends_on = if i >= 3 {
                vec![format!("call_{}", i - 3)]
            } else {
                vec![]
            };
            BatchCallItem {
                call: make_call(&format!("call_{i}"), tool_name, ToolAccessMode::ReadOnly),
                depends_on,
            }
        })
        .collect();
    let outcome = mock
        .execute_batch(
            BatchRequest {
                batch_id: "bench-batch-1".to_string(),
                calls: batch_calls,
                max_concurrency: 3,
                inline_byte_budget: 256,
            },
            &RuleBasedExecutorPolicy::default(),
        )
        .expect("batch execution succeeds");
    assert_eq!(outcome.outcomes.len(), 6);

    let mut adapter_payload_bytes: usize = 0;
    for call_outcome in &outcome.outcomes {
        assert_eq!(call_outcome.status, BatchCallStatus::Succeeded);
        assert!(call_outcome.inline_output.is_none());
        let handle = call_outcome
            .offloaded_result
            .as_ref()
            .expect("large output offloaded");
        let preview = mock.preview(handle, 180).expect("byte-budget preview");
        assert!(preview.len() <= 180);
        adapter_payload_bytes += serde_json::to_vec(handle).expect("handle json").len();
        adapter_payload_bytes += preview.len();
    }

    let adapter_rounds: usize = 2; // 1 progressive discovery/schema round + 1 batched execution round
    let adapter_schema_bytes: usize = serde_json::to_vec(&directory_hits).expect("dir json").len()
        + serde_json::to_vec(&loaded_schemas)
            .expect("loaded schemas json")
            .len();

    let rounds_reduction_pct =
        ((naive_rounds - adapter_rounds) as f64 / naive_rounds as f64) * 100.0;
    let schema_reduction_pct =
        ((naive_schema_bytes - adapter_schema_bytes) as f64 / naive_schema_bytes as f64) * 100.0;
    let payload_reduction_pct =
        ((naive_payload_bytes - adapter_payload_bytes) as f64 / naive_payload_bytes as f64) * 100.0;

    let summary = json!({
        "benchmark": "axon_ops_adapter_offline_efficiency",
        "naive": {
            "rounds": naive_rounds,
            "schema_bytes": naive_schema_bytes,
            "payload_bytes": naive_payload_bytes
        },
        "adapter": {
            "rounds": adapter_rounds,
            "schema_bytes": adapter_schema_bytes,
            "payload_bytes": adapter_payload_bytes
        },
        "reduction_pct": {
            "rounds": (rounds_reduction_pct * 100.0).round() / 100.0,
            "schema_bytes": (schema_reduction_pct * 100.0).round() / 100.0,
            "payload_bytes": (payload_reduction_pct * 100.0).round() / 100.0
        }
    });
    eprintln!("{summary}");

    assert!(
        rounds_reduction_pct >= 50.0,
        "expected rounds reduction >= 50%, got {rounds_reduction_pct:.2}%"
    );
    assert!(
        schema_reduction_pct >= 60.0,
        "expected schema bytes reduction >= 60%, got {schema_reduction_pct:.2}%"
    );
    assert!(
        payload_reduction_pct >= 70.0,
        "expected payload bytes reduction >= 70%, got {payload_reduction_pct:.2}%"
    );
}
