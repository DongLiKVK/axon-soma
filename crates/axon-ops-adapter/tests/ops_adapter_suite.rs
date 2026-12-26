use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axon_ops_adapter::{
    CapabilityProbe, DisabledOpsProvider, ExecutorPolicy, LoadedToolSchema, MockOpsProvider,
    OPS_PROTOCOL_VERSION, OpsCapabilities, OpsError, OpsJsonRpcRequest, OpsProcessSpec,
    OpsProviderRegistry, OpsTransportKind, PermissionMode, ResultHandle, ResultStore,
    RuleBasedExecutorPolicy, SchemaLoader, ToolDirectory, ToolDirectoryEntry,
    WorkspacePermissionRules, default_safe_command_prefixes, is_safe_auto_command,
    reject_legacy_ops_api,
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
fn permission_mode_names_aliases_and_serde() {
    assert_eq!(PermissionMode::default(), PermissionMode::SafeAuto);
    for (mode, name, alias) in [
        (PermissionMode::PlanOnly, "plan_only", "plan"),
        (PermissionMode::SafeAuto, "safe_auto", "safe"),
        (PermissionMode::AutoEdit, "auto_edit", "edit"),
        (PermissionMode::AskAll, "ask_all", "ask"),
    ] {
        assert_eq!(mode.as_str(), name);
        for input in [name, alias] {
            let padded = format!(" {} ", input.to_ascii_uppercase());
            assert_eq!(PermissionMode::parse_str(&padded), Some(mode));
        }
        let value = serde_json::to_value(mode).unwrap();
        assert_eq!(value, json!(name));
        let decoded: PermissionMode = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, mode);
    }
    assert_eq!(PermissionMode::parse_str("unknown"), None);
    assert_eq!(PermissionMode::parse_str(" "), None);
}

#[test]
fn safe_auto_command_checks_tokens_and_shell_characters() {
    let prefixes = default_safe_command_prefixes();
    for command in [
        "cargo test --workspace --locked",
        "cargo check",
        "git status",
        "git diff HEAD",
        "rg \"fn main\" src",
        "ls -la",
        "  git\t  branch --list  ",
    ] {
        assert!(is_safe_auto_command(command, &prefixes), "{command:?}");
    }
    for command in [
        " ",
        "cargo testing",
        "cargo test && rm -rf /",
        "git status | cat",
        "rg foo > out.txt",
        "git log $(id)",
        "ls; pwd",
        "rg foo < input",
        "ls `id`",
        "pwd\n",
        "git\rstatus",
        "ls \0",
        "echo hi",
        "git branch -D main",
        "git\tbranch  --move main next",
        "cargo clippy --fix",
        "git diff --output=/tmp/x",
        "git diff --output out",
        "git diff --ext-diff",
        "git log --exec=id",
        "rg foo --replace bar",
    ] {
        assert!(!is_safe_auto_command(command, &prefixes), "{command:?}");
    }
    let custom = [" ".to_string(), "  custom  inspect ".to_string()];
    assert!(is_safe_auto_command("custom\tinspect file", &custom));
    assert!(!is_safe_auto_command("custom inspectable", &custom));
}

#[test]
fn permission_modes_cover_read_edit_command_and_mcp_calls() {
    use PermissionMode::{AskAll, AutoEdit, PlanOnly, SafeAuto};

    let policy = RuleBasedExecutorPolicy::default();
    assert_eq!(policy.permission_mode, SafeAuto);
    let read = make_call("read", "read_file", ToolAccessMode::ReadOnly);
    let edit = make_call("edit", "edit_file", ToolAccessMode::Mutating);
    let write = make_call("write", "write_file", ToolAccessMode::Mutating);
    let mcp = make_call("mcp", "mcp__server__update", ToolAccessMode::Mutating);
    let mut safe = make_call("safe", "run_command", ToolAccessMode::Mutating);
    safe.arguments = json!({"command": "cargo test"});
    let mut other = make_call("other", "run_command", ToolAccessMode::Mutating);
    other.arguments = json!({"command": "echo hi"});

    for mode in [PlanOnly, SafeAuto, AutoEdit, AskAll] {
        assert!(matches!(
            policy.evaluate_with_mode(&read, mode),
            ExecDecision::Allow { .. }
        ));
        for (call, auto_modes) in [
            (&edit, &[AutoEdit][..]),
            (&write, &[AutoEdit][..]),
            (&safe, &[SafeAuto, AutoEdit][..]),
            (&other, &[][..]),
            (&mcp, &[][..]),
        ] {
            let result = policy.evaluate_with_mode(call, mode);
            let expected = if mode == PlanOnly {
                matches!(result, ExecDecision::Deny { .. })
            } else if auto_modes.contains(&mode) {
                matches!(result, ExecDecision::Allow { .. })
            } else {
                matches!(result, ExecDecision::PromptUser { .. })
            };
            assert!(expected, "{mode:?} {}: {result:?}", call.call_id);
        }
    }
}

#[test]
fn permission_overrides_respect_denials_and_plan_only() {
    use PermissionMode::{AskAll, AutoEdit, PlanOnly, SafeAuto};

    let mut policy = RuleBasedExecutorPolicy {
        permission_mode: AskAll,
        prompt_on_mutating: false,
        ..RuleBasedExecutorPolicy::default()
    };
    let edit = make_call("edit", "edit_file", ToolAccessMode::Mutating);
    assert!(matches!(
        policy.evaluate(&edit),
        ExecDecision::PromptUser { .. }
    ));
    policy.allow_tools.insert(edit.tool_name.clone());
    assert!(matches!(policy.evaluate(&edit), ExecDecision::Allow { .. }));
    assert!(matches!(
        policy.evaluate_with_mode(&edit, PlanOnly),
        ExecDecision::Deny { .. }
    ));

    policy.prompt_on_mutating = true;
    for name in ["background", "edit_file", "run_command"] {
        policy.allow_tools.insert(name.to_string());
        if name != "background" {
            policy.deny_tools.insert(name.to_string());
        }
        let mut call = make_call("denied", name, ToolAccessMode::Mutating);
        call.arguments = json!({"command": "git status"});
        for mode in [AutoEdit, SafeAuto] {
            assert!(matches!(
                policy.evaluate_with_mode(&call, mode),
                ExecDecision::Deny { .. }
            ));
        }
    }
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
fn workspace_rules_precedence_legacy_deny_plan_only_allow_mode_default() {
    use PermissionMode::{AskAll, AutoEdit, PlanOnly, SafeAuto};

    let mut policy = RuleBasedExecutorPolicy {
        prompt_on_mutating: false,
        ..RuleBasedExecutorPolicy::default()
    };
    policy.apply_workspace_rules(WorkspacePermissionRules {
        allow_tools: vec!["background".to_string(), "edit_file".to_string()],
        deny_tools: vec!["delete_file".to_string()],
        allow_command_prefixes: vec!["npm test".to_string()],
        deny_command_prefixes: vec!["npm publish".to_string()],
        allow_write_globs: vec!["src/**/*.rs".to_string()],
        deny_write_globs: vec!["src/secret/**".to_string()],
    });
    assert!(!policy.workspace_rules().is_empty());

    // 1. Legacy API wins over everything (including workspace allow_tools).
    let legacy = make_call("legacy", "background", ToolAccessMode::Mutating);
    assert!(matches!(
        policy.evaluate_with_mode(&legacy, SafeAuto),
        ExecDecision::Deny { reason } if reason.contains("forbidden legacy ops API")
    ));

    // 2. Explicit deny wins over PlanOnly, allow_*, AutoEdit, and prompt_on_mutating = false.
    let mut denied_tool = make_call("del", "delete_file", ToolAccessMode::Mutating);
    denied_tool.arguments = json!({"path": "src/lib.rs"});
    for mode in [PlanOnly, SafeAuto, AutoEdit, AskAll] {
        assert!(matches!(
            policy.evaluate_with_mode(&denied_tool, mode),
            ExecDecision::Deny { reason } if reason.contains("denied by policy")
        ));
    }

    let mut denied_cmd = make_call("cmd-deny", "run_command", ToolAccessMode::Mutating);
    denied_cmd.arguments = json!({"command": "npm test && npm publish"});
    for mode in [PlanOnly, SafeAuto, AutoEdit, AskAll] {
        assert!(matches!(
            policy.evaluate_with_mode(&denied_cmd, mode),
            ExecDecision::Deny { reason } if reason.contains("denied prefix")
        ));
    }

    let mut denied_write = make_call("write-deny", "edit_file", ToolAccessMode::Mutating);
    denied_write.arguments = json!({"path": "./src\\secret\\keys.rs"});
    for mode in [PlanOnly, SafeAuto, AutoEdit, AskAll] {
        assert!(matches!(
            policy.evaluate_with_mode(&denied_write, mode),
            ExecDecision::Deny { reason } if reason.contains("denied by workspace glob")
        ));
    }

    // 3. PlanOnly wins over explicit allow rules for mutating calls.
    let mut allowed_edit = make_call("edit-ok", "edit_file", ToolAccessMode::Mutating);
    allowed_edit.arguments = json!({"path": "src/main.rs"});
    assert!(matches!(
        policy.evaluate_with_mode(&allowed_edit, PlanOnly),
        ExecDecision::Deny { reason } if reason.contains("plan_only")
    ));

    // 4. Explicit allow rules win over AskAll / SafeAuto mode defaults when not denied or PlanOnly.
    assert!(matches!(
        policy.evaluate_with_mode(&allowed_edit, AskAll),
        ExecDecision::Allow { .. }
    ));

    let mut allowed_cmd = make_call("cmd-ok", "run_command", ToolAccessMode::Mutating);
    allowed_cmd.arguments = json!({"command": "npm test -- --watch=false"});
    assert!(matches!(
        policy.evaluate_with_mode(&allowed_cmd, AskAll),
        ExecDecision::Allow { .. }
    ));

    // Allow command prefix still rejects shell metachars and dangerous flags.
    let mut unsafe_cmd = make_call("cmd-meta", "run_command", ToolAccessMode::Mutating);
    unsafe_cmd.arguments = json!({"command": "npm test && echo done"});
    assert!(matches!(
        policy.evaluate_with_mode(&unsafe_cmd, AskAll),
        ExecDecision::PromptUser { .. }
    ));
}

#[test]
fn chained_dangerous_commands_blocked_across_modes_and_allow_tools() {
    use PermissionMode::{AutoEdit, SafeAuto};

    let mut policy = RuleBasedExecutorPolicy {
        prompt_on_mutating: false,
        ..RuleBasedExecutorPolicy::default()
    };
    policy.allow_tools.insert("run_command".to_string());
    policy
        .allow_tools
        .insert("start_background_command".to_string());
    policy.apply_workspace_rules(WorkspacePermissionRules {
        allow_tools: vec![
            "run_command".to_string(),
            "start_background_command".to_string(),
        ],
        deny_command_prefixes: vec![
            "rm -rf".to_string(),
            "git push --force".to_string(),
            "git push -f".to_string(),
        ],
        ..WorkspacePermissionRules::default()
    });

    let bypass_attempts = [
        "echo ok && rm -rf /",
        "git status; git push --force origin main",
        "ls | rm -rf build",
        "FOO=1 rm -rf tmp",
        "git status\nrm -rf /",
        "git status\rrm -rf /",
        "sudo env BAR=\"a b\" rm -rf /tmp/x",
        "cmd /c \"rm -rf /\"",
        "powershell -c 'git push -f origin main'",
        "echo \"unclosed && rm -rf /",
        "git status || git push origin main --force",
    ];

    for tool_name in ["run_command", "start_background_command"] {
        for cmd in bypass_attempts {
            let mut call = make_call("danger", tool_name, ToolAccessMode::Mutating);
            call.arguments = json!({"command": cmd});
            for mode in [SafeAuto, AutoEdit] {
                assert!(
                    matches!(
                        policy.evaluate_with_mode(&call, mode),
                        ExecDecision::Deny { .. }
                    ),
                    "expected Deny for tool={tool_name} mode={mode:?} cmd={cmd:?}"
                );
            }
        }
    }

    // Even with empty deny_command_prefixes, built-in dangerous chaining interception blocks them.
    let mut default_rules_policy = RuleBasedExecutorPolicy::default();
    default_rules_policy
        .allow_tools
        .insert("run_command".to_string());
    for cmd in [
        "echo ok && rm -rf /",
        "git status; git push --force origin main",
        "ls | rm -rf build",
        "FOO=1 rm -rf tmp",
        "git status\nrm -rf /",
    ] {
        let mut call = make_call("builtin-danger", "run_command", ToolAccessMode::Mutating);
        call.arguments = json!({"command": cmd});
        for mode in [SafeAuto, AutoEdit] {
            assert!(
                matches!(
                    default_rules_policy.evaluate_with_mode(&call, mode),
                    ExecDecision::Deny { .. }
                ),
                "expected built-in Deny for mode={mode:?} cmd={cmd:?}"
            );
        }
    }
}

#[test]
fn write_glob_deny_overrides_auto_edit_and_allow_write_globs() {
    use PermissionMode::{AutoEdit, PlanOnly, SafeAuto};

    let mut policy = RuleBasedExecutorPolicy::default();
    policy.apply_workspace_rules(WorkspacePermissionRules {
        allow_write_globs: vec!["src/**/*.rs".to_string(), "docs/*.md".to_string()],
        deny_write_globs: vec![
            "**/.env*".to_string(),
            "src/generated/**".to_string(),
            "docs/?.md".to_string(),
        ],
        ..WorkspacePermissionRules::default()
    });

    // deny_write_globs overrides AutoEdit and allow_write_globs (supports `path` and `file_path`, `\` and `./`).
    for (tool, args) in [
        ("edit_file", json!({"path": "./src\\generated\\schema.rs"})),
        ("write_file", json!({"file_path": ".env.local"})),
        ("write_file", json!({"path": "config/.env"})),
        ("edit_file", json!({"file_path": "docs/a.md"})),
    ] {
        let mut call = make_call("denied-write", tool, ToolAccessMode::Mutating);
        call.arguments = args;
        for mode in [AutoEdit, SafeAuto] {
            assert!(
                matches!(
                    policy.evaluate_with_mode(&call, mode),
                    ExecDecision::Deny { .. }
                ),
                "expected Deny for {tool} {:?} under {mode:?}",
                call.arguments
            );
        }
    }

    // allow_write_globs allows writes in SafeAuto when not denied and not PlanOnly.
    for (tool, args) in [
        ("edit_file", json!({"path": "src/lib.rs"})),
        ("write_file", json!({"file_path": "./src\\nested\\mod.rs"})),
        ("write_file", json!({"path": "docs/readme.md"})),
    ] {
        let mut call = make_call("allowed-write", tool, ToolAccessMode::Mutating);
        call.arguments = args;
        assert!(
            matches!(
                policy.evaluate_with_mode(&call, SafeAuto),
                ExecDecision::Allow { .. }
            ),
            "expected Allow in SafeAuto for {tool} {:?}",
            call.arguments
        );
        assert!(
            matches!(
                policy.evaluate_with_mode(&call, PlanOnly),
                ExecDecision::Deny { .. }
            ),
            "expected Deny in PlanOnly for {tool} {:?}",
            call.arguments
        );
    }

    // Unmatched write path in SafeAuto still prompts user.
    let mut unmatched = make_call("unmatched", "write_file", ToolAccessMode::Mutating);
    unmatched.arguments = json!({"path": "Cargo.toml"});
    assert!(matches!(
        policy.evaluate_with_mode(&unmatched, SafeAuto),
        ExecDecision::PromptUser { .. }
    ));
}

#[test]
fn workspace_permission_rules_json_roundtrip() {
    let empty = WorkspacePermissionRules::default();
    assert!(empty.is_empty());
    let decoded_empty: WorkspacePermissionRules = serde_json::from_str("{}").unwrap();
    assert_eq!(decoded_empty, empty);
    assert!(decoded_empty.is_empty());

    let rules = WorkspacePermissionRules {
        allow_tools: vec!["format_file".to_string()],
        deny_tools: vec!["delete_repo".to_string()],
        allow_command_prefixes: vec!["cargo check".to_string()],
        deny_command_prefixes: vec!["rm -rf".to_string(), "git push --force".to_string()],
        allow_write_globs: vec!["src/**/*.rs".to_string()],
        deny_write_globs: vec!["**/.env*".to_string()],
    };
    assert!(!rules.is_empty());

    let encoded = serde_json::to_string(&rules).unwrap();
    let decoded: WorkspacePermissionRules = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, rules);
}
