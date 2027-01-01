use super::*;
use axon_protocol::ToolAccessMode;

fn make_cmd_call(command: &str) -> ToolCallRequest {
    ToolCallRequest {
        call_id: "call_test".to_string(),
        tool_name: "run_command".to_string(),
        arguments: serde_json::json!({ "command": command }),
        access_mode: ToolAccessMode::Mutating,
        timeout_ms: None,
    }
}

fn isolated_bridge() -> (tempfile::TempDir, SessionBridge) {
    let dir = tempfile::tempdir().unwrap();
    let bridge = SessionBridge::open(crate::BridgeConfig {
        data_dir: dir.path().join("data"),
        workspace_root: Some(dir.path().join("project")),
        gateway: None,
        engine: None,
        budget_limits: Default::default(),
    })
    .unwrap();
    bridge.ops.configure_sandbox(
        SandboxProfile::WorkspaceStandard,
        false,
        sandbox::ManagedSandboxConfig {
            daemon_endpoint: None,
            disable_container_probe: true,
            disable_implicit_helper_discovery: true,
            ..Default::default()
        },
    );
    bridge
        .create_session(crate::CreateSessionRequest {
            session_id: "local".into(),
            model_id: "m".into(),
            provider_id: "p".into(),
            timestamp_ms: 1,
        })
        .unwrap();
    (dir, bridge)
}

#[test]
fn full_auto_scopes_commands_without_retroactive_approval() {
    let (dir, bridge) = isolated_bridge();
    let command = "git log -4 --oneline; git status --short | wc -l";
    bridge
        .set_permission_mode("local", PermissionMode::AutoEdit)
        .unwrap();
    assert!(matches!(
        bridge
            .prepare_tool_call("local", 1, make_cmd_call(command), true, 2)
            .unwrap(),
        PreparedToolCall::Pending(_)
    ));
    let pending = bridge.list_approvals("local").unwrap();
    assert_eq!(pending.len(), 1);
    bridge
        .set_permission_mode("local", PermissionMode::FullAuto)
        .unwrap();
    assert_eq!(
        bridge.list_sessions().unwrap()[0].permission_mode,
        PermissionMode::FullAuto
    );
    let root = bridge.workspace_root();
    for cmd in [
        command,
        r#"python -B -c "import pathlib as p; print(list(p.Path('.').iterdir()))""#,
    ] {
        let prepared = bridge
            .prepare_tool_call("local", 1, make_cmd_call(cmd), true, 3)
            .unwrap();
        assert!(
            matches!(prepared, PreparedToolCall::Execute { auto_root: Some(ref path), .. } if path == &root)
        );
    }
    assert_eq!(bridge.list_approvals("local").unwrap(), pending);
    let edit = bridge
        .invoke_tool(
            "local",
            crate::InvokeToolRequest {
                tool_name: "write_file".into(),
                arguments: serde_json::json!({"path":"ok.txt","content":"ok"}),
                timestamp_ms: 4,
            },
        )
        .unwrap();
    assert!(edit.result.unwrap().ok);
    assert_eq!(fs::read_to_string(root.join("ok.txt")).unwrap(), "ok");
    let fork = bridge
        .fork_session(
            "local",
            crate::ForkSessionRequest {
                target_turn: 0,
                new_session_id: "copy".into(),
                timestamp_ms: 5,
            },
        )
        .unwrap();
    assert_eq!(fork.permission_mode, PermissionMode::SafeAuto);
    let other = dir.path().join("other");
    fs::create_dir(&other).unwrap();
    bridge.set_workspace_root(other).unwrap();
    assert_eq!(
        bridge
            .resume_session("local")
            .unwrap()
            .summary
            .permission_mode,
        PermissionMode::SafeAuto
    );
    assert!(
        bridge
            .ops
            .execute_bound_call(&make_cmd_call(command), Some(&root), 1024, None, None, None)
            .is_err()
    );
}

#[tokio::test]
async fn full_auto_keeps_denies_and_never_falls_back_to_an_unconfined_shell() {
    let (_dir, bridge) = isolated_bridge();
    bridge.apply_runtime_permission_rules(WorkspacePermissionRules {
        deny_command_prefixes: vec!["git push".into()],
        deny_write_globs: vec!["protected/**".into()],
        ..Default::default()
    });
    bridge
        .set_permission_mode("local", PermissionMode::FullAuto)
        .unwrap();
    for cmd in [
        "git status; git push origin main",
        "git status; git -C ../axon-rs log",
        "cat .ssh/id_rsa",
        "echo hi && rm -rf tmp",
    ] {
        assert!(
            bridge
                .prepare_tool_call("local", 1, make_cmd_call(cmd), true, 2)
                .is_err(),
            "{cmd}"
        );
    }
    assert!(
        bridge
            .invoke_tool(
                "local",
                crate::InvokeToolRequest {
                    tool_name: "write_file".into(),
                    arguments: serde_json::json!({"path":"protected/a","content":"bad"}),
                    timestamp_ms: 3,
                }
            )
            .is_err()
    );
    bridge.ops.configure_sandbox(
        SandboxProfile::ContainerStrict,
        false,
        sandbox::ManagedSandboxConfig {
            disable_container_probe: true,
            ..Default::default()
        },
    );
    let req = crate::InvokeToolRequest {
        tool_name: "invoke_tool".into(),
        arguments: serde_json::json!({"name":"run_command","arguments":{"command":"echo hi && echo test > result.txt"}}),
        timestamp_ms: 4,
    };
    for res in [
        bridge.invoke_tool("local", req.clone()).unwrap(),
        bridge.invoke_tool_async("local", req).await.unwrap(),
    ] {
        assert!(res.approval.is_none());
        let result = res.result.unwrap();
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("container_unavailable"));
    }
    assert!(!bridge.workspace_root().join("result.txt").exists());
    assert!(bridge.list_approvals("local").unwrap().is_empty());
    bridge
        .ops
        .configure_sandbox(SandboxProfile::Off, false, Default::default());
    assert!(
        bridge
            .set_permission_mode("local", PermissionMode::FullAuto)
            .is_err()
    );
}

#[test]
fn derive_safe_rule_blocks_chained_and_mutating_commands() {
    let workspace = Path::new(".");
    let rules = WorkspacePermissionRules::default();

    let chained = make_cmd_call("git status --short | head -20; echo \"---\"");
    let chained_err = derive_safe_rule(workspace, &chained, &rules)
        .expect_err("chained command must not persist reusable rule");
    assert!(
        chained_err
            .to_string()
            .contains("chained or shell-interpolated command"),
        "unexpected error: {chained_err}"
    );

    let safe = make_cmd_call("git status --short");
    let safe_rule = derive_safe_rule(workspace, &safe, &rules)
        .expect("simple git status command should produce rule");
    assert_eq!(safe_rule.preview_label(), "git status");

    let mutating = make_cmd_call("git push origin main");
    let mutating_err = derive_safe_rule(workspace, &mutating, &rules)
        .expect_err("git push must not persist reusable rule");
    assert!(
        mutating_err.to_string().contains("mutating git subcommand"),
        "unexpected error: {mutating_err}"
    );
}
