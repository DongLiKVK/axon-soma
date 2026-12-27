#![forbid(unsafe_code)]

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_ops_adapter::PermissionMode;
use axon_protocol::UsageProvenance;
#[cfg(target_os = "windows")]
use axon_protocol::{ToolAccessMode, ToolCallRequest};
use http::header::CONTENT_TYPE;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
#[cfg(target_os = "windows")]
use soma_core::LocalWorkspaceOps;
use soma_core::config::ToolLoadingMode;
#[cfg(target_os = "windows")]
use soma_core::sandbox::{ManagedSandboxConfig, SandboxViolationKind, validate_command_policy};
use soma_core::sandbox::{SandboxProfile, build_sandboxed_command_with_env, collect_sanitized_env};
use soma_core::{
    BridgeConfig, ConfigureGatewayRequest, CreateSessionRequest, DEFAULT_CMD_TIMEOUT_MS,
    GatewayApiFormat, PROGRESSIVE_CORE_TOOLS, SessionBridge, SubmitTurnRequest,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

type CapturedRequests = Arc<Mutex<Vec<(String, Value)>>>;

async fn spawn_mock_openai(
    replies: Vec<String>,
) -> (String, CapturedRequests, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let captured: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);
    let replies = Arc::new(replies);
    let idx = Arc::new(AtomicUsize::new(0));

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            let reps = Arc::clone(&replies);
            let i = Arc::clone(&idx);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap_in = Arc::clone(&cap);
                    let reps_in = Arc::clone(&reps);
                    let idx_in = Arc::clone(&i);
                    async move {
                        let path = req.uri().path().to_string();
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        cap_in.lock().push((path, val));
                        let k = idx_in.fetch_add(1, Ordering::SeqCst);
                        let body = reps_in.get(k).cloned().unwrap_or_else(|| {
                            "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n".to_string()
                        });
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(body)))
                                .expect("resp"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}/v1"), captured, task)
}

async fn spawn_mock_anthropic(
    reply_text: &'static str,
) -> (String, CapturedRequests, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let captured: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap_in = Arc::clone(&cap);
                    async move {
                        let path = req.uri().path().to_string();
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        cap_in.lock().push((path, val));
                        let sse = format!(
                            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_w5\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock-model\",\"content\":[],\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}}}}\n\n\
                             event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
                             event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{reply_text}\"}}}}\n\n\
                             event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
                             event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":5}}}}\n\n\
                             event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                        );
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .expect("resp"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), captured, task)
}

fn tool_call_sse(call_id: &str, name: &str, args: &Value) -> String {
    let args_str = serde_json::to_string(args).expect("args");
    let escaped = serde_json::to_string(&args_str).expect("escaped");
    format!(
        "data: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped}}}}}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":20}}}}\n\ndata: [DONE]\n\n"
    )
}

fn open_bridge(data_dir: &std::path::Path, ws: &std::path::Path, endpoint: &str) -> SessionBridge {
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(ws.to_path_buf()),
        gateway: Some(GatewayConfig {
            provider_id: "mock".to_string(),
            endpoint_url: endpoint.to_string(),
            default_model: "mock-model".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 5_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        }),
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge");
    bridge.set_tool_loading_mode(ToolLoadingMode::Progressive);
    bridge
}

fn create_sess(bridge: &SessionBridge, id: &str) {
    bridge
        .create_session(CreateSessionRequest {
            session_id: id.to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock".to_string(),
            timestamp_ms: 1_000,
        })
        .expect("create session");
}

#[cfg(target_os = "windows")]
fn make_cmd_call(id: &str, command: &str) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.to_string(),
        tool_name: "run_command".to_string(),
        arguments: json!({ "command": command }),
        access_mode: ToolAccessMode::Mutating,
        timeout_ms: None,
    }
}

#[cfg(target_os = "windows")]
fn cmd_available(bin: &str) -> bool {
    std::process::Command::new(bin)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// ============================================================================
// P0-1: Windows cmd.exe /D /S /C raw_arg quote preservation & safety guards
// ============================================================================

#[cfg(target_os = "windows")]
#[test]
fn p0_1_windows_run_command_preserves_double_quotes_and_guards() {
    let base = tempdir().expect("base");
    let space_ws = base.path().join("space dir ws");
    fs::create_dir_all(&space_ws).expect("mkdir");

    let ops = LocalWorkspaceOps::new(space_ws.clone()).expect("ops");
    ops.configure_sandbox(
        SandboxProfile::WorkspaceStandard,
        false,
        ManagedSandboxConfig::disabled(),
    );

    // 1. Python inline script with double quotes, single quotes, semicolons, and spaces.
    let py_out = ops
        .execute_single_approved(
            &make_cmd_call("py-quote", r#"python -c "import sys; print('ok', 1 + 1)""#),
            0,
        )
        .expect("py exec");
    assert!(
        py_out.ok,
        "python -c failed: preview={}, err={:?}",
        py_out.output_preview, py_out.error
    );
    assert!(
        py_out.output_preview.contains("ok 2"),
        "preview={}",
        py_out.output_preview
    );

    // 2. Node inline script if node is installed locally.
    if cmd_available("node") {
        let node_out = ops
            .execute_single_approved(
                &make_cmd_call(
                    "node-quote",
                    r#"node -e "const s = 'hello world'; console.log(s)""#,
                ),
                0,
            )
            .expect("node exec");
        assert!(
            node_out.ok,
            "node -e failed: preview={}, err={:?}",
            node_out.output_preview, node_out.error
        );
        assert!(
            node_out.output_preview.contains("hello world"),
            "preview={}",
            node_out.output_preview
        );
    }

    // 3. Space-containing workspace path and exit code passthrough.
    let exit_out = ops
        .execute_single_approved(
            &make_cmd_call(
                "py-exit",
                r#"python -c "import os, sys; print(os.path.basename(os.getcwd())); sys.exit(7)""#,
            ),
            0,
        )
        .expect("py exit exec");
    assert!(!exit_out.ok, "expected exit code 7 to mark ok=false");
    assert!(
        exit_out.output_preview.contains("space dir ws"),
        "preview={}",
        exit_out.output_preview
    );
    assert!(
        exit_out.output_preview.contains("exit_code=7"),
        "preview={}",
        exit_out.output_preview
    );

    // 4. Wave 6 allows multiline commands through policy validation while keeping NUL byte,
    //    EncodedCommand, and traversal blocked.
    assert!(
        validate_command_policy(
            &space_ws,
            "echo a\necho b",
            SandboxProfile::WorkspaceStandard,
        )
        .is_ok(),
        "multiline commands are now handled safely by Wave 6"
    );

    let nul_err =
        validate_command_policy(&space_ws, "echo a\0b", SandboxProfile::WorkspaceStandard)
            .expect_err("NUL byte must be blocked");
    assert_eq!(nul_err.kind, SandboxViolationKind::NullByte);

    let enc_err = validate_command_policy(
        &space_ws,
        "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("PowerShell -EncodedCommand must stay blocked");
    assert_eq!(enc_err.kind, SandboxViolationKind::PowerShellEncodedCommand);

    let trav_err = validate_command_policy(
        &space_ws,
        r"type ..\secret.txt",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("parent traversal must stay blocked");
    assert_eq!(trav_err.kind, SandboxViolationKind::PathTraversal);
}

// ============================================================================
// P0-2: Isolated env retains read-only toolchain dirs while stripping secrets
// ============================================================================

#[test]
fn p0_2_sandbox_env_preserves_toolchain_paths_and_strips_secrets() {
    let ws = tempdir().expect("ws");
    let fake_home = tempdir().expect("fake_home");
    let rustup = fake_home.path().join(".rustup");
    let cargo = fake_home.path().join(".cargo");
    fs::create_dir_all(&rustup).expect("mkdir .rustup");
    fs::create_dir_all(&cargo).expect("mkdir .cargo");

    let explicit = vec![
        ("PATH", "/usr/bin"),
        ("RUSTUP_HOME", "/opt/rustup"),
        ("CARGO_HOME", "/opt/cargo"),
        ("GOPATH", "/opt/go"),
        ("GOROOT", "/opt/goroot"),
        ("DEEPSEEK_API_KEY", "sk-ds-secret"),
        ("OPENAI_API_KEY", "sk-oai-secret"),
        ("ANTHROPIC_API_KEY", "sk-ant-secret"),
        ("CARGO_REGISTRY_TOKEN", "cargo-reg-tok"),
    ];
    for profile in [
        SandboxProfile::WorkspaceStandard,
        SandboxProfile::WorkspaceStrict,
    ] {
        let filtered = collect_sanitized_env(explicit.clone(), profile, Some(ws.path()));
        assert_eq!(
            filtered.get("RUSTUP_HOME").map(String::as_str),
            Some("/opt/rustup")
        );
        assert_eq!(
            filtered.get("CARGO_HOME").map(String::as_str),
            Some("/opt/cargo")
        );
        assert_eq!(filtered.get("GOPATH").map(String::as_str), Some("/opt/go"));
        assert_eq!(
            filtered.get("GOROOT").map(String::as_str),
            Some("/opt/goroot")
        );
        for secret in [
            "DEEPSEEK_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "CARGO_REGISTRY_TOKEN",
        ] {
            assert!(!filtered.contains_key(secret), "{secret} must be stripped");
        }
    }

    // Fallback derivation from USERPROFILE / HOME when RUSTUP_HOME / CARGO_HOME are unset.
    let home_str = fake_home.path().to_string_lossy().into_owned();
    let derived_source = vec![
        ("PATH", "/usr/bin"),
        ("USERPROFILE", home_str.as_str()),
        ("HOME", home_str.as_str()),
        ("DEEPSEEK_API_KEY", "sk-ds-secret"),
        ("OPENAI_API_KEY", "sk-oai-secret"),
        ("ANTHROPIC_API_KEY", "sk-ant-secret"),
    ];
    let strict_derived = collect_sanitized_env(
        derived_source,
        SandboxProfile::WorkspaceStrict,
        Some(ws.path()),
    );
    assert_eq!(
        strict_derived.get("RUSTUP_HOME").map(String::as_str),
        Some(rustup.to_string_lossy().as_ref())
    );
    assert_eq!(
        strict_derived.get("CARGO_HOME").map(String::as_str),
        Some(cargo.to_string_lossy().as_ref())
    );
    assert!(!strict_derived.contains_key("DEEPSEEK_API_KEY"));
    assert!(!strict_derived.contains_key("OPENAI_API_KEY"));
    assert!(!strict_derived.contains_key("ANTHROPIC_API_KEY"));
    #[cfg(windows)]
    assert!(!strict_derived.contains_key("USERPROFILE"));

    // Live cargo --version check when host toolchain directories exist.
    let host_home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    if let Some(hh) = host_home {
        let host_rustup = std::path::PathBuf::from(&hh).join(".rustup");
        let host_cargo = std::path::PathBuf::from(&hh).join(".cargo");
        if host_rustup.is_dir() && host_cargo.is_dir() {
            let empty_profile = tempdir().expect("empty_profile");
            let mut env_pairs: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
                .filter(|(k, _)| {
                    let s = k.to_string_lossy();
                    !s.eq_ignore_ascii_case("USERPROFILE")
                        && !s.eq_ignore_ascii_case("HOME")
                        && !s.eq_ignore_ascii_case("RUSTUP_HOME")
                        && !s.eq_ignore_ascii_case("CARGO_HOME")
                })
                .collect();
            env_pairs.push((
                "USERPROFILE".into(),
                empty_profile.path().as_os_str().to_os_string(),
            ));
            env_pairs.push((
                "HOME".into(),
                empty_profile.path().as_os_str().to_os_string(),
            ));
            env_pairs.push(("RUSTUP_HOME".into(), host_rustup.into_os_string()));
            env_pairs.push(("CARGO_HOME".into(), host_cargo.into_os_string()));

            let (mut cmd, _rep) = build_sandboxed_command_with_env(
                ws.path(),
                "cargo --version",
                SandboxProfile::WorkspaceStandard,
                env_pairs,
            )
            .expect("build cargo --version");
            let out = cmd.output().expect("run cargo --version");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("cargo "),
                "cargo --version failed: status={:?} stdout={stdout} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

// ============================================================================
// P1-1: DEFAULT_CMD_TIMEOUT_MS=30_000 & repeat-failure recovery hint
// ============================================================================

#[tokio::test]
async fn p1_1_default_cmd_timeout_is_30s_and_repeat_failure_injects_recovery_hint() {
    assert_eq!(DEFAULT_CMD_TIMEOUT_MS, 30_000);

    let (url, captured, srv) = spawn_mock_openai(vec![
        tool_call_sse(
            "call_fail_1",
            "run_command",
            &json!({ "command": "python -m unittest soma_definitely_missing_mod_1" }),
        ),
        tool_call_sse(
            "call_fail_2",
            "run_command",
            &json!({ "command": "python -m unittest soma_definitely_missing_mod_2" }),
        ),
        "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"switched strategy\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":8}}\n\ndata: [DONE]\n\n".to_string(),
    ])
    .await;

    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let bridge = open_bridge(data_dir.path(), ws.path(), &url);
    create_sess(&bridge, "w5-hint");
    bridge
        .set_permission_mode("w5-hint", PermissionMode::AutoEdit)
        .expect("auto_edit");

    let out = bridge
        .submit_turn(
            "w5-hint",
            SubmitTurnRequest {
                content: "run check".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(5),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("turn");
    assert_eq!(out.output_text.as_deref(), Some("switched strategy"));

    let reqs = captured.lock();
    assert_eq!(reqs.len(), 3, "expected 3 model rounds");

    let r1_tools = serde_json::to_string(&reqs[0].1["tools"]).expect("r1 tools");
    let r2_tools = serde_json::to_string(&reqs[1].1["tools"]).expect("r2 tools");
    let r3_tools = serde_json::to_string(&reqs[2].1["tools"]).expect("r3 tools");
    assert_eq!(r1_tools, r2_tools);
    assert_eq!(r2_tools, r3_tools);

    let r1_sys = reqs[0].1["messages"][0].to_string();
    let r2_sys = reqs[1].1["messages"][0].to_string();
    let r3_sys = reqs[2].1["messages"][0].to_string();
    assert_eq!(r1_sys, r2_sys);
    assert_eq!(r2_sys, r3_sys);

    // 1st failure must NOT include [Hint].
    let r2_msgs = serde_json::to_string(&reqs[1].1["messages"]).expect("r2 msgs");
    assert!(
        !r2_msgs.contains("[Hint]"),
        "first failure must not inject repeat-failure hint: {r2_msgs}"
    );

    // 2nd consecutive failure of run_command MUST include [Hint].
    let r3_last_msg = reqs[2].1["messages"]
        .as_array()
        .and_then(|arr| arr.last())
        .map(Value::to_string)
        .unwrap_or_default();
    assert!(
        r3_last_msg.contains("[Hint]") && r3_last_msg.contains("workspace-relative paths"),
        "second consecutive failure must append actionable hint: {r3_last_msg}"
    );

    srv.abort();
}

// ============================================================================
// P2-1: Lean 11 core tool schemas (<= 3,800 B) & concise output system prompt
// ============================================================================

#[tokio::test]
async fn p2_1_progressive_core_tools_schema_under_3800_bytes_and_concise_prompt() {
    // 1. OpenAI-compatible wire format.
    let (oai_url, oai_cap, oai_srv) = spawn_mock_openai(vec![
        "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n".to_string(),
    ])
    .await;
    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let bridge = open_bridge(data_dir.path(), ws.path(), &oai_url);
    create_sess(&bridge, "w5-oai");
    let _ = bridge
        .submit_turn(
            "w5-oai",
            SubmitTurnRequest {
                content: "hi".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("oai turn");

    let (oai_tools_bytes, oai_sys_text) = {
        let reqs = oai_cap.lock();
        assert_eq!(reqs.len(), 1);
        let tools = reqs[0].1["tools"].as_array().expect("oai tools array");
        assert_eq!(tools.len(), PROGRESSIVE_CORE_TOOLS.len());
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert_eq!(names, PROGRESSIVE_CORE_TOOLS);
        let tools_bytes = serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len();
        let sys = reqs[0].1["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        (tools_bytes, sys)
    };
    oai_srv.abort();

    // 2. Anthropic Messages wire format.
    let (anth_url, anth_cap, anth_srv) = spawn_mock_anthropic("ok").await;
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("mock".to_string()),
            endpoint_url: Some(anth_url),
            default_model: Some("mock-model".to_string()),
            api_format: GatewayApiFormat::AnthropicMessages,
            api_key: None,
            api_key_env: None,
            timeout_ms: Some(5_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        })
        .expect("configure anthropic");
    create_sess(&bridge, "w5-anth");
    let _ = bridge
        .submit_turn(
            "w5-anth",
            SubmitTurnRequest {
                content: "hi".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("anth turn");

    let (anth_tools_bytes, anth_sys_text) = {
        let reqs = anth_cap.lock();
        assert_eq!(reqs.len(), 1);
        let tools = reqs[0].1["tools"].as_array().expect("anth tools array");
        assert_eq!(tools.len(), PROGRESSIVE_CORE_TOOLS.len());
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, PROGRESSIVE_CORE_TOOLS);
        let tools_bytes = serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len();
        let sys = serde_json::to_string(&reqs[0].1["system"]).expect("sys");
        (tools_bytes, sys)
    };
    anth_srv.abort();

    assert!(
        oai_tools_bytes <= 3_800,
        "OpenAI core tools schema exceeded 3,800 B: {oai_tools_bytes} B"
    );
    assert!(
        anth_tools_bytes <= 3_800,
        "Anthropic core tools schema exceeded 3,800 B: {anth_tools_bytes} B"
    );
    for sys in [&oai_sys_text, &anth_sys_text] {
        assert!(
            sys.contains("Reply in the user's language unless asked otherwise."),
            "missing user-language reply rule in system prompt: {sys}"
        );
        assert!(
            sys.contains("Keep final responses concise"),
            "missing concise output rule in system prompt: {sys}"
        );
        assert!(
            sys.contains("Read target files and callers upfront in parallel")
                && sys.contains("read_file")
                && sys.contains("paths[]")
                && sys.contains("list_files"),
            "missing parallel read-only batching hint in system prompt: {sys}"
        );
    }
}
