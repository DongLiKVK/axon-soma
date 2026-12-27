#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ffi::OsString;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_ops_adapter::{PermissionMode, RuleBasedExecutorPolicy};
use axon_protocol::{ExecDecision, ToolAccessMode, ToolCallRequest, UsageProvenance};
use http::header::CONTENT_TYPE;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::config::ToolLoadingMode;
use soma_core::sandbox::{
    SandboxProfile, WindowsShellBackend, collect_sanitized_env, collect_sanitized_env_os,
    detect_windows_shell, is_disallowed_windows_bash_path, probe_niubash_binary,
    resolve_windows_shell_with_env_and_probe,
};
#[cfg(target_os = "windows")]
use soma_core::sandbox::{
    SandboxViolationKind, build_sandboxed_command_with_env_and_shell, validate_command_policy,
};
use soma_core::{
    BridgeConfig, BridgeEvent, ConfigureGatewayRequest, CreateSessionRequest, GatewayApiFormat,
    InvokeToolRequest, LocalWorkspaceOps, PROGRESSIVE_CORE_TOOLS, READ_FILE_INLINE_BUDGET,
    SessionBridge, SubmitTurnRequest, WorkspaceCheckpointStore, WorkspacePermissionRules,
    build_harness_system_prompt_for_shell, scan_small_workspace_snapshot,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

type CapturedRequests = Arc<Mutex<Vec<(String, Value)>>>;

fn make_env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, OsString> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), OsString::from(*v)))
        .collect()
}

fn env_lookup(map: &BTreeMap<String, OsString>) -> impl Fn(&str) -> Option<OsString> + '_ {
    move |key: &str| {
        map.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
    }
}

fn make_tool_call(
    id: &str,
    name: &str,
    args: Value,
    access_mode: ToolAccessMode,
) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.to_string(),
        tool_name: name.to_string(),
        arguments: args,
        access_mode,
        timeout_ms: None,
    }
}

#[cfg(target_os = "windows")]
fn run_with_shell(
    ws: &Path,
    command: &str,
    profile: SandboxProfile,
    env_source: Vec<(OsString, OsString)>,
    shell: &WindowsShellBackend,
) -> std::process::Output {
    let (mut cmd, _report) =
        build_sandboxed_command_with_env_and_shell(ws, command, profile, env_source, shell)
            .expect("build command with explicit shell");
    cmd.output().expect("execute command with explicit shell")
}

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
                            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_w8\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock-model\",\"content\":[],\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}}}}\n\n\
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

fn multi_tool_call_sse(calls: &[(&str, &str, Value)]) -> String {
    let mut deltas = Vec::new();
    for (idx, (call_id, name, args)) in calls.iter().enumerate() {
        let args_str = serde_json::to_string(args).expect("args");
        let escaped = serde_json::to_string(&args_str).expect("escaped");
        deltas.push(format!(
            "{{\"index\":{idx},\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped}}}}}"
        ));
    }
    format!(
        "data: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":20}}}}\n\ndata: [DONE]\n\n",
        deltas.join(",")
    )
}

fn stop_sse(text: &str) -> String {
    format!(
        "data: {{\"model\":\"mock-model\",\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":8}}}}\n\ndata: [DONE]\n\n"
    )
}

fn open_bridge(data_dir: &Path, ws: &Path, endpoint: &str) -> SessionBridge {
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

// ============================================================================
// 1. Three-tier shell detection (Niubash -> GitBash -> CmdExe) & live proof
// ============================================================================

#[test]
fn w8_01_three_tier_shell_detection_and_niubash_live() {
    assert!(is_disallowed_windows_bash_path(Path::new(
        r"C:\Windows\System32\bash.exe"
    )));
    assert!(is_disallowed_windows_bash_path(Path::new(
        r"C:\Users\demo\AppData\Local\Microsoft\WindowsApps\bash.exe"
    )));

    let fake_root = tempdir().expect("fake root");
    let niu_override = fake_root.path().join("override").join("niu.exe");
    let niu_path_dir = fake_root.path().join("bin_niu");
    let niu_in_path = niu_path_dir.join("niu.exe");
    let local_app = fake_root.path().join("local");
    let niu_local = local_app.join("Programs").join("niubash").join("niu.exe");
    let user_prof = fake_root.path().join("home");
    let niu_dsh = user_prof
        .join(".dsh")
        .join("profiles")
        .join("desktop")
        .join("node_modules")
        .join("dsh-ops")
        .join("runtime")
        .join("win32-x64")
        .join("niubash")
        .join("niu.exe");
    let git_root = fake_root.path().join("Git");
    let git_bin_bash = git_root.join("bin").join("bash.exe");
    let git_usr_bin = git_root.join("usr").join("bin");

    for p in [
        &niu_override,
        &niu_in_path,
        &niu_local,
        &niu_dsh,
        &git_bin_bash,
    ] {
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(p, b"mock").expect("write");
    }
    fs::create_dir_all(&git_usr_bin).expect("mkdir usr/bin");

    // Corrupted fake niu.exe must fail real probe_niubash_binary.
    assert!(!probe_niubash_binary(&niu_override));

    // Explicit override wins over PATH, LOCALAPPDATA, USERPROFILE, and GitBash.
    let env_all = make_env_map(&[
        ("SOMA_WINDOWS_NIUBASH", &niu_override.to_string_lossy()),
        ("PATH", &niu_path_dir.to_string_lossy()),
        ("LOCALAPPDATA", &local_app.to_string_lossy()),
        ("USERPROFILE", &user_prof.to_string_lossy()),
        ("SOMA_WINDOWS_BASH", &git_bin_bash.to_string_lossy()),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_all), |_| true),
        WindowsShellBackend::Niubash {
            niu_exe: niu_override.clone(),
        }
    );

    // PATH niu.exe wins when override absent.
    let env_path = make_env_map(&[
        ("PATH", &niu_path_dir.to_string_lossy()),
        ("LOCALAPPDATA", &local_app.to_string_lossy()),
        ("USERPROFILE", &user_prof.to_string_lossy()),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_path), |_| true),
        WindowsShellBackend::Niubash {
            niu_exe: niu_in_path,
        }
    );

    // LOCALAPPDATA niu.exe wins over USERPROFILE dsh-ops niu.exe.
    let env_local = make_env_map(&[
        ("LOCALAPPDATA", &local_app.to_string_lossy()),
        ("USERPROFILE", &user_prof.to_string_lossy()),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_local), |_| true),
        WindowsShellBackend::Niubash { niu_exe: niu_local }
    );

    // USERPROFILE dsh-ops runtime niu.exe discovered when present.
    let env_dsh = make_env_map(&[("USERPROFILE", &user_prof.to_string_lossy())]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_dsh), |_| true),
        WindowsShellBackend::Niubash { niu_exe: niu_dsh }
    );

    // When niubash probe fails, falls back cleanly to GitBash (ignoring WSL stub).
    let env_fb = make_env_map(&[
        ("SOMA_WINDOWS_NIUBASH", &niu_override.to_string_lossy()),
        ("SOMA_WINDOWS_BASH", &git_bin_bash.to_string_lossy()),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_fb), |_| false),
        WindowsShellBackend::GitBash {
            bash_exe: git_bin_bash.clone(),
            usr_bin: Some(git_usr_bin.clone()),
        }
    );

    // SOMA_WINDOWS_SHELL=bash skips Niubash and selects GitBash.
    let env_bash = make_env_map(&[
        ("SOMA_WINDOWS_SHELL", "bash"),
        ("SOMA_WINDOWS_NIUBASH", &niu_override.to_string_lossy()),
        ("SOMA_WINDOWS_BASH", &git_bin_bash.to_string_lossy()),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_bash), |_| true),
        WindowsShellBackend::GitBash {
            bash_exe: git_bin_bash,
            usr_bin: Some(git_usr_bin),
        }
    );

    // SOMA_WINDOWS_SHELL=cmd forces CmdExe.
    let env_cmd = make_env_map(&[
        ("SOMA_WINDOWS_SHELL", "cmd"),
        ("SOMA_WINDOWS_NIUBASH", &niu_override.to_string_lossy()),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_cmd), |_| true),
        WindowsShellBackend::CmdExe
    );

    // WSL stub with failing niubash falls back to CmdExe.
    let env_wsl = make_env_map(&[
        ("SOMA_WINDOWS_NIUBASH", &niu_override.to_string_lossy()),
        ("SOMA_WINDOWS_BASH", r"C:\Windows\System32\bash.exe"),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env_and_probe(env_lookup(&env_wsl), |_| false),
        WindowsShellBackend::CmdExe
    );

    // Live host check.
    let detected = detect_windows_shell();
    eprintln!("W8 detected WindowsShellBackend: {detected:?}");

    #[cfg(target_os = "windows")]
    if let WindowsShellBackend::Niubash { ref niu_exe } = detected {
        assert!(probe_niubash_binary(niu_exe));
        let ws = tempdir().expect("ws");
        let space_ws = ws.path().join("space ws");
        fs::create_dir_all(&space_ws).expect("mkdir");
        let mut env_pairs: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(k, _)| {
                let s = k.to_string_lossy();
                !s.eq_ignore_ascii_case("DEEPSEEK_API_KEY")
                    && !s.eq_ignore_ascii_case("OPENAI_API_KEY")
                    && !s.eq_ignore_ascii_case("AWS_SECRET_ACCESS_KEY")
            })
            .collect();
        env_pairs.push(("DEEPSEEK_API_KEY".into(), "sk-w8-ds-canary".into()));
        env_pairs.push(("OPENAI_API_KEY".into(), "sk-w8-oai-canary".into()));
        env_pairs.push(("AWS_SECRET_ACCESS_KEY".into(), "aws-w8-canary".into()));

        // Single-quoted pipe intact.
        let py_out = run_with_shell(
            &space_ws,
            r#"python -c "print('a|b', 1+1)""#,
            SandboxProfile::WorkspaceStandard,
            env_pairs.clone(),
            &detected,
        );
        assert!(
            py_out.status.success() && String::from_utf8_lossy(&py_out.stdout).contains("a|b 2"),
            "niubash pipe failed: out={} err={}",
            String::from_utf8_lossy(&py_out.stdout),
            String::from_utf8_lossy(&py_out.stderr)
        );

        // Heredoc + ls/cat/tail + /C untouched + exit code 7.
        let hd_out = run_with_shell(
            &space_ws,
            "cat <<'EOF' > hd.txt\nfirst\nsecond|pipe\nEOF\nls && cat hd.txt && tail -n 1 hd.txt && echo /C",
            SandboxProfile::WorkspaceStandard,
            env_pairs.clone(),
            &detected,
        );
        let hd_stdout = String::from_utf8_lossy(&hd_out.stdout);
        assert!(
            hd_out.status.success()
                && hd_stdout.contains("hd.txt")
                && hd_stdout.contains("second|pipe")
                && hd_stdout.contains("/C"),
            "niubash heredoc/ls/cat/tail//C failed: {hd_stdout}"
        );

        let ex7 = run_with_shell(
            &space_ws,
            "pwd; exit 7",
            SandboxProfile::WorkspaceStandard,
            env_pairs.clone(),
            &detected,
        );
        assert_eq!(ex7.status.code(), Some(7));

        // Zero secret leak in env output.
        let env_out = run_with_shell(
            &space_ws,
            "env",
            SandboxProfile::WorkspaceStandard,
            env_pairs.clone(),
            &detected,
        );
        let env_stdout = String::from_utf8_lossy(&env_out.stdout);
        for canary in [
            "DEEPSEEK_API_KEY",
            "sk-w8-ds-canary",
            "OPENAI_API_KEY",
            "sk-w8-oai-canary",
            "AWS_SECRET_ACCESS_KEY",
            "aws-w8-canary",
        ] {
            assert!(!env_stdout.contains(canary), "secret leaked: {canary}");
        }

        // Guardrails enforced prior to niubash spawn.
        assert_eq!(
            validate_command_policy(
                &space_ws,
                "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
                SandboxProfile::WorkspaceStandard,
            )
            .unwrap_err()
            .kind,
            SandboxViolationKind::PowerShellEncodedCommand
        );
        assert_eq!(
            validate_command_policy(
                &space_ws,
                "cat ../secret.txt",
                SandboxProfile::WorkspaceStandard,
            )
            .unwrap_err()
            .kind,
            SandboxViolationKind::PathTraversal
        );
        assert_eq!(
            validate_command_policy(
                &space_ws,
                "cat ~/.ssh/id_rsa",
                SandboxProfile::WorkspaceStandard,
            )
            .unwrap_err()
            .kind,
            SandboxViolationKind::CredentialStoreAccess
        );
        assert_eq!(
            validate_command_policy(
                &space_ws,
                "curl https://example.com",
                SandboxProfile::WorkspaceStrict,
            )
            .unwrap_err()
            .kind,
            SandboxViolationKind::RestrictedNetworkCommand
        );

        // Native cargo --version when host toolchain dirs exist.
        if let Some(hh) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
            && PathBuf::from(&hh).join(".rustup").is_dir()
            && PathBuf::from(&hh).join(".cargo").is_dir()
        {
            let cargo_out = run_with_shell(
                &space_ws,
                "cargo --version",
                SandboxProfile::WorkspaceStandard,
                env_pairs,
                &detected,
            );
            assert!(
                cargo_out.status.success()
                    && String::from_utf8_lossy(&cargo_out.stdout).contains("cargo "),
                "niubash cargo --version failed: out={} err={}",
                String::from_utf8_lossy(&cargo_out.stdout),
                String::from_utf8_lossy(&cargo_out.stderr)
            );
        }
    }
}

// ============================================================================
// 2. read_file single-file compat + multi-path batch + fail-closed security
// ============================================================================

#[test]
fn w8_02_read_file_single_and_multi_path_batch_security() {
    let ws = tempdir().expect("ws");
    let outside = tempdir().expect("outside");
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "TOP_SECRET").expect("write secret");
    fs::write(ws.path().join("a.txt"), "alpha_1\nalpha_2\n").expect("write a");
    fs::write(ws.path().join("b.txt"), "beta_1\n").expect("write b");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // 1. Single-file compatibility.
    let single = ops
        .execute_single_approved(
            &make_tool_call(
                "s1",
                "read_file",
                json!({ "path": "a.txt", "start_line": 2, "end_line": 2 }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("single");
    assert!(single.ok && single.output_preview.contains("L2: alpha_2"));

    // 2. Multi-path batch with one missing file.
    let batch = ops
        .execute_single_approved(
            &make_tool_call(
                "b1",
                "read_file",
                json!({ "paths": ["a.txt", "b.txt", "missing.txt"] }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("batch");
    assert!(batch.ok, "batch failed: {:?}", batch.error);
    assert!(
        batch
            .output_preview
            .contains("=== a.txt (lines 1..=2 of 2) ===")
    );
    assert!(batch.output_preview.contains("L1: alpha_1"));
    assert!(
        batch
            .output_preview
            .contains("=== b.txt (lines 1..=1 of 1) ===")
    );
    assert!(batch.output_preview.contains("L1: beta_1"));
    assert!(batch.output_preview.contains("=== missing.txt ==="));
    assert!(batch.output_preview.contains("[error: path not found]"));

    // 3. Any out-of-workspace / traversal path rejects the ENTIRE batch.
    let trav = ops
        .execute_single_approved(
            &make_tool_call(
                "b-trav",
                "read_file",
                json!({ "paths": ["a.txt", "../secret.txt"] }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("trav");
    assert!(!trav.ok, "traversal in batch must fail entire call");
    assert!(!trav.output_preview.contains("alpha_1"));

    let abs_out = ops
        .execute_single_approved(
            &make_tool_call(
                "b-abs",
                "read_file",
                json!({ "paths": ["a.txt", secret.to_string_lossy()] }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("abs_out");
    assert!(
        !abs_out.ok,
        "external abs path in batch must fail entire call"
    );
    assert!(!abs_out.output_preview.contains("TOP_SECRET"));

    // 4. Empty paths and >16 paths rejected.
    let empty = ops
        .execute_single_approved(
            &make_tool_call(
                "b-empty",
                "read_file",
                json!({ "paths": [] }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("empty");
    assert!(!empty.ok);

    let too_many: Vec<String> = (0..17).map(|i| format!("f{i}.txt")).collect();
    let over = ops
        .execute_single_approved(
            &make_tool_call(
                "b-over",
                "read_file",
                json!({ "paths": too_many }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("over");
    assert!(!over.ok);

    // 5. Large 2-file batch fits within dynamic 2x inline budget (96 KiB) with zero tail loss,
    //    while explicit READ_FILE_INLINE_BUDGET truncates on line boundary and offloads.
    let big_content = (1..=850)
        .map(|i| format!("row_{i:03}_abcdefghijklmnopqrstuvwxyz_END"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(ws.path().join("big1.txt"), format!("{big_content}\n")).expect("big1");
    fs::write(ws.path().join("big2.txt"), format!("{big_content}\n")).expect("big2");
    let big_auto = ops
        .execute_single_approved(
            &make_tool_call(
                "b-big-auto",
                "read_file",
                json!({ "paths": ["big1.txt", "big2.txt"] }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("big auto");
    assert!(big_auto.ok);
    assert!(big_auto.offloaded_handle.is_none());
    assert!(big_auto.output_preview.contains("=== big1.txt"));
    assert!(big_auto.output_preview.contains("=== big2.txt"));
    let big = ops
        .execute_single_approved(
            &make_tool_call(
                "b-big",
                "read_file",
                json!({ "paths": ["big1.txt", "big2.txt"] }),
                ToolAccessMode::ReadOnly,
            ),
            READ_FILE_INLINE_BUDGET,
        )
        .expect("big");
    assert!(big.ok);
    assert!(big.offloaded_handle.is_some());
    assert!(big.output_preview.len() <= READ_FILE_INLINE_BUDGET);
}

// ============================================================================
// 3. remove_file extended discovery, checkpoint rewind, and strict boundaries
// ============================================================================

#[test]
fn w8_03_remove_file_extended_discovery_checkpoint_and_guards() {
    assert!(!PROGRESSIVE_CORE_TOOLS.contains(&"remove_file"));

    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let outside = tempdir().expect("outside");
    let ext_file = outside.path().join("outside.txt");
    fs::write(&ext_file, "keep").expect("write outside");
    fs::create_dir_all(ws.path().join("subdir")).expect("mkdir sub");
    fs::create_dir_all(ws.path().join(".git")).expect("mkdir .git");
    fs::create_dir_all(ws.path().join(".soma")).expect("mkdir .soma");
    fs::write(ws.path().join(".git/config"), "[core]\n").expect("write .git/config");
    fs::write(ws.path().join(".soma/config.json"), "{}\n").expect("write .soma/config.json");
    let tmp_file = ws.path().join("tmp_verify.py");
    fs::write(&tmp_file, "print('temp')\n").expect("write tmp");

    let bridge = open_bridge(data_dir.path(), ws.path(), "http://127.0.0.1:9/v1");
    create_sess(&bridge, "w8-rm");
    bridge
        .set_permission_mode("w8-rm", PermissionMode::AutoEdit)
        .expect("auto_edit");

    // 1. Discover remove_file via load_tools.
    let loaded = bridge
        .invoke_tool(
            "w8-rm",
            InvokeToolRequest {
                tool_name: "load_tools".to_string(),
                arguments: json!({ "query": "remove" }),
                timestamp_ms: 1_001,
            },
        )
        .expect("load_tools");
    let loaded_preview = loaded.result.expect("res").output["preview"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        loaded_preview.contains("remove_file"),
        "expected remove_file in load_tools(query=remove): {loaded_preview}"
    );

    // 2. Delete regular file via invoke_tool and verify checkpoint restores it.
    let rm_resp = bridge
        .invoke_tool(
            "w8-rm",
            InvokeToolRequest {
                tool_name: "invoke_tool".to_string(),
                arguments: json!({ "name": "remove_file", "arguments": { "path": "tmp_verify.py" } }),
                timestamp_ms: 1_002,
            },
        )
        .expect("invoke remove_file");
    let rm_res = rm_resp.result.expect("rm result");
    assert!(rm_res.ok, "remove_file failed: {rm_res:?}");
    assert!(!tmp_file.exists(), "tmp_verify.py must be deleted");

    let store = WorkspaceCheckpointStore::new(data_dir.path(), "w8-rm").expect("cp store");
    let cps = store.list_checkpoints().expect("list cps");
    assert!(
        !cps.is_empty(),
        "checkpoint must be captured before remove_file"
    );
    let cp_id = &cps.last().expect("last cp").checkpoint_id;
    let restored = store.restore_checkpoint(ws.path(), cp_id).expect("restore");
    assert!(restored.restored_files.iter().any(|p| p == "tmp_verify.py"));
    assert_eq!(
        fs::read_to_string(&tmp_file).expect("read restored"),
        "print('temp')\n"
    );

    // 3. Refuse directories, .git, .soma, outside paths.
    for bad_path in [
        "subdir".to_string(),
        ".git/config".to_string(),
        ".soma/config.json".to_string(),
        "../outside.txt".to_string(),
        ext_file.to_string_lossy().into_owned(),
    ] {
        let denied_or_failed = match bridge.invoke_tool(
            "w8-rm",
            InvokeToolRequest {
                tool_name: "invoke_tool".to_string(),
                arguments: json!({ "name": "remove_file", "arguments": { "path": bad_path } }),
                timestamp_ms: 1_003,
            },
        ) {
            Err(_) => true,
            Ok(resp) => resp.status != "executed" || resp.result.as_ref().is_some_and(|r| !r.ok),
        };
        assert!(denied_or_failed, "remove_file must refuse '{bad_path}'");
    }

    // 4. Policy matrix check.
    let mut policy = RuleBasedExecutorPolicy::default();
    policy.apply_workspace_rules(WorkspacePermissionRules {
        deny_write_globs: vec!["*.env".to_string()],
        ..WorkspacePermissionRules::default()
    });
    let normal_rm = make_tool_call(
        "p1",
        "remove_file",
        json!({ "path": "tmp_verify.py" }),
        ToolAccessMode::Mutating,
    );
    let env_rm = make_tool_call(
        "p2",
        "remove_file",
        json!({ "path": "secret.env" }),
        ToolAccessMode::Mutating,
    );
    let git_rm = make_tool_call(
        "p3",
        "remove_file",
        json!({ "path": ".git/HEAD" }),
        ToolAccessMode::Mutating,
    );
    assert!(matches!(
        policy.evaluate_with_mode(&normal_rm, PermissionMode::AutoEdit),
        ExecDecision::Allow { .. }
    ));
    assert!(matches!(
        policy.evaluate_with_mode(&env_rm, PermissionMode::AutoEdit),
        ExecDecision::Deny { .. }
    ));
    assert!(matches!(
        policy.evaluate_with_mode(&git_rm, PermissionMode::AutoEdit),
        ExecDecision::Deny { .. }
    ));
    assert!(matches!(
        policy.evaluate_with_mode(&normal_rm, PermissionMode::SafeAuto),
        ExecDecision::PromptUser { .. }
    ));
    assert!(matches!(
        policy.evaluate_with_mode(&normal_rm, PermissionMode::AskAll),
        ExecDecision::PromptUser { .. }
    ));
    assert!(matches!(
        policy.evaluate_with_mode(&normal_rm, PermissionMode::PlanOnly),
        ExecDecision::Deny { .. }
    ));
}

// ============================================================================
// 4. Visible-history [Hint] / [Budget] dedupe & zero KV prefix drift
// ============================================================================

#[tokio::test]
async fn w8_04_visible_hint_and_budget_dedupe_zero_kv_drift() {
    let (url, captured, srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "f1",
            "run_command",
            json!({ "command": "python -m unittest soma_missing_w8_1" }),
        )]),
        multi_tool_call_sse(&[(
            "f2",
            "run_command",
            json!({ "command": "python -m unittest soma_missing_w8_2" }),
        )]),
        multi_tool_call_sse(&[
            ("l1", "list_files", json!({ "max_entries": 1 })),
            (
                "f3",
                "run_command",
                json!({ "command": "python -m unittest soma_missing_w8_3" }),
            ),
        ]),
        stop_sse("done"),
    ])
    .await;

    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    fs::write(ws.path().join("hello.txt"), "hi").expect("write");
    let bridge = open_bridge(data_dir.path(), ws.path(), &url);
    create_sess(&bridge, "w8-dedupe");
    bridge
        .set_permission_mode("w8-dedupe", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let mut rx = bridge.subscribe();

    let out = bridge
        .submit_turn(
            "w8-dedupe",
            SubmitTurnRequest {
                content: "run".to_string(),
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
    assert_eq!(out.output_text.as_deref(), Some("done"));

    let mut prefix_shas = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let BridgeEvent::PromptPlanned {
            session_id,
            prefix_sha256,
            ..
        } = ev
            && session_id == "w8-dedupe"
        {
            prefix_shas.push(prefix_sha256);
        }
    }
    assert_eq!(prefix_shas.len(), 4);
    for sha in &prefix_shas[1..] {
        assert_eq!(sha, &prefix_shas[0], "prefix_sha256 drifted across rounds");
    }

    let reqs = captured.lock();
    assert_eq!(reqs.len(), 4);
    // Round 0->1 (1st failure): 0 [Hint].
    let r1_str = serde_json::to_string(&reqs[1].1["messages"]).expect("r1");
    assert!(!r1_str.contains("[Hint]"));
    // Round 1->2 (2nd failure): 1 [Hint].
    let r2_str = serde_json::to_string(&reqs[2].1["messages"]).expect("r2");
    assert_eq!(r2_str.matches("[Hint]").count(), 1);
    // Round 2->3 (3rd failure + multi-tool at remaining=2): STILL 1 [Hint] (deduped!), 1 [Budget].
    let r3_str = serde_json::to_string(&reqs[3].1["messages"]).expect("r3");
    assert_eq!(
        r3_str.matches("[Hint]").count(),
        1,
        "duplicate [Hint] was not deduped in visible history: {r3_str}"
    );
    assert_eq!(
        r3_str.matches("[Budget] 2 tool round(s) remaining").count(),
        1,
        "[Budget] must appear only once on the final tool call: {r3_str}"
    );

    srv.abort();
}

// ============================================================================
// 5. search_text long-line centered window & match_byte
// ============================================================================

#[test]
fn w8_05_search_text_long_line_centered_window_and_match_byte() {
    let ws = tempdir().expect("ws");
    let prefix_utf8 = format!("{}{}", "中".repeat(60), "x".repeat(420)); // 60*3 + 420 = 600 bytes
    let needle = "TARGET_NEEDLE_TOKEN";
    let long_line = format!("{prefix_utf8}{needle}{}", "y".repeat(400));
    let expected_byte = prefix_utf8.len();
    fs::write(ws.path().join("min.js"), format!("{long_line}\n")).expect("write min.js");
    fs::write(
        ws.path().join("short.txt"),
        "short line has TARGET_NEEDLE_TOKEN here\n",
    )
    .expect("write short.txt");

    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");

    // Case-sensitive substring.
    let res = ops
        .execute_single_approved(
            &make_tool_call(
                "st-1",
                "search_text",
                json!({ "query": needle, "case_sensitive": true, "path": "min.js" }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("search");
    assert!(res.ok);
    assert!(
        res.output_preview.contains(needle),
        "centered window must expose needle: {}",
        res.output_preview
    );
    assert!(
        res.output_preview
            .contains(&format!("[clipped; match_byte={expected_byte}]")),
        "missing exact match_byte marker: {}",
        res.output_preview
    );
    assert!(
        res.output_preview.len() < 400,
        "clipped long line unexpectedly large: {}",
        res.output_preview.len()
    );

    // Case-insensitive substring.
    let res_ci = ops
        .execute_single_approved(
            &make_tool_call(
                "st-2",
                "search_text",
                json!({ "query": "target_needle_token", "case_sensitive": false, "path": "min.js" }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("search ci");
    assert!(
        res_ci.ok
            && res_ci.output_preview.contains(needle)
            && res_ci
                .output_preview
                .contains(&format!("[clipped; match_byte={expected_byte}]"))
    );

    // Regex search.
    let res_re = ops
        .execute_single_approved(
            &make_tool_call(
                "st-3",
                "search_text",
                json!({ "query": "TARGET_[A-Z]+_TOKEN", "is_regex": true, "path": "min.js" }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("search re");
    assert!(
        res_re.ok
            && res_re.output_preview.contains(needle)
            && res_re
                .output_preview
                .contains(&format!("[clipped; match_byte={expected_byte}]"))
    );

    // Short line stays unclipped.
    let res_short = ops
        .execute_single_approved(
            &make_tool_call(
                "st-4",
                "search_text",
                json!({ "query": needle, "path": "short.txt" }),
                ToolAccessMode::ReadOnly,
            ),
            0,
        )
        .expect("search short");
    assert!(res_short.ok && !res_short.output_preview.contains("[clipped;"));
}

// ============================================================================
// 6. Dynamic shell prompt & <= 3,600 B core 11 schema budget (zero remove_file)
// ============================================================================

#[tokio::test]
async fn w8_06_dynamic_shell_prompt_and_3600b_schema_budget() {
    let ws = tempdir().expect("ws");

    let niu_prompt = build_harness_system_prompt_for_shell(
        ws.path(),
        Some(&WindowsShellBackend::Niubash {
            niu_exe: PathBuf::from(r"C:\niubash\niu.exe"),
        }),
    );
    assert!(niu_prompt.contains("bash (niubash on Windows)"));
    assert!(niu_prompt.contains("Read target files and callers upfront"));
    assert!(niu_prompt.contains("Verify proportionally"));
    assert!(niu_prompt.contains("paths[]"));
    assert!(niu_prompt.contains("no blind rewrites"));
    assert!(niu_prompt.contains("rm -f"));
    assert!(niu_prompt.contains("avoid temp scripts"));
    assert!(niu_prompt.contains("unless an error requires them"));
    assert!(
        niu_prompt.len() <= 1_400,
        "system prompt bloated: {} B",
        niu_prompt.len()
    );

    let bash_prompt = build_harness_system_prompt_for_shell(
        ws.path(),
        Some(&WindowsShellBackend::GitBash {
            bash_exe: PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
            usr_bin: Some(PathBuf::from(r"C:\Program Files\Git\usr\bin")),
        }),
    );
    assert!(bash_prompt.contains("bash (Git Bash on Windows)"));

    let cmd_prompt =
        build_harness_system_prompt_for_shell(ws.path(), Some(&WindowsShellBackend::CmdExe));
    assert!(cmd_prompt.contains("cmd.exe (/D /S /C)"));

    // OpenAI wire format.
    let (oai_url, oai_cap, oai_srv) = spawn_mock_openai(vec![stop_sse("ok")]).await;
    let data_dir = tempdir().expect("data");
    let bridge = open_bridge(data_dir.path(), ws.path(), &oai_url);
    create_sess(&bridge, "w8-oai");
    let _ = bridge
        .submit_turn(
            "w8-oai",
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
    let oai_tools_bytes = {
        let reqs = oai_cap.lock();
        let tools = reqs[0].1["tools"].as_array().expect("oai tools");
        assert_eq!(tools.len(), 11);
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(!names.contains(&"remove_file"));
        serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len()
    };
    oai_srv.abort();

    // Anthropic wire format.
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
        .expect("anth cfg");
    create_sess(&bridge, "w8-anth");
    let _ = bridge
        .submit_turn(
            "w8-anth",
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
    let anth_tools_bytes = {
        let reqs = anth_cap.lock();
        let tools = reqs[0].1["tools"].as_array().expect("anth tools");
        assert_eq!(tools.len(), 11);
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(!names.contains(&"remove_file"));
        serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len()
    };
    anth_srv.abort();

    eprintln!(
        "W8 budget proof: openai_tools={oai_tools_bytes} B, anthropic_tools={anth_tools_bytes} B"
    );
    assert!(
        oai_tools_bytes <= 3_600,
        "OpenAI core tools schema exceeded 3,600 B: {oai_tools_bytes} B"
    );
    assert!(
        anth_tools_bytes <= 3_550,
        "Anthropic core tools schema exceeded 3,550 B: {anth_tools_bytes} B"
    );
}

// ============================================================================
// 7. Policy-denied tool calls return error tool_result instead of silent drop
// ============================================================================

#[tokio::test]
async fn w8_07_policy_denied_tool_call_returns_error_result_to_llm() {
    let (url, captured, srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "call_deny_1",
            "run_command",
            json!({ "command": "rm -rf /tmp/nonexistent_w81" }),
        )]),
        stop_sse("switched away from rm -rf"),
    ])
    .await;

    let data_dir = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let bridge = open_bridge(data_dir.path(), ws.path(), &url);
    create_sess(&bridge, "w81-deny");
    bridge
        .set_permission_mode("w81-deny", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let mut rx = bridge.subscribe();

    let out = bridge
        .submit_turn(
            "w81-deny",
            SubmitTurnRequest {
                content: "cleanup".to_string(),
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
    assert_eq!(
        out.output_text.as_deref(),
        Some("switched away from rm -rf")
    );

    let mut prefix_shas = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let BridgeEvent::PromptPlanned {
            session_id,
            prefix_sha256,
            ..
        } = ev
            && session_id == "w81-deny"
        {
            prefix_shas.push(prefix_sha256);
        }
    }
    assert_eq!(prefix_shas.len(), 2);
    assert_eq!(prefix_shas[0], prefix_shas[1]);

    {
        let reqs = captured.lock();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].1["tools"], reqs[1].1["tools"]);
        assert_eq!(reqs[0].1["messages"][0], reqs[1].1["messages"][0]);
        let r2_msgs = reqs[1].1["messages"].as_array().expect("messages");
        let tool_msg = r2_msgs
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_deny_1")
            .expect("denied tool call must return a tool message to LLM");
        let content = tool_msg["content"].as_str().unwrap_or("");
        assert!(
            content.contains("status=error")
                && content.contains("rm -rf")
                && content.contains("rm -f"),
            "unexpected denied tool message content: {content}"
        );
    }

    let detail = bridge.resume_session("w81-deny").expect("get session");
    let call_cnt = detail
        .records
        .iter()
        .filter(|r| matches!(r.event, axon_session::RolloutEvent::ToolCallRecorded { .. }))
        .count();
    let res_cnt = detail
        .records
        .iter()
        .filter(|r| {
            matches!(
                r.event,
                axon_session::RolloutEvent::ToolResultRecorded { .. }
            )
        })
        .count();
    assert_eq!(call_cnt, 1);
    assert_eq!(
        res_cnt, 1,
        "denied tool call must not be silently swallowed"
    );

    srv.abort();
}

// ============================================================================
// 8. Frozen small-workspace file snapshot & zero KV-cache drift
// ============================================================================

#[tokio::test]
async fn w8_08_small_workspace_snapshot_and_kv_freeze() {
    // Empty workspace -> None
    let empty_ws = tempdir().expect("empty ws");
    assert_eq!(scan_small_workspace_snapshot(empty_ws.path()), None);

    // Small workspace with skipped dirs -> sorted compact snapshot
    let small_ws = tempdir().expect("small ws");
    std::fs::create_dir_all(small_ws.path().join("src")).expect("src");
    std::fs::create_dir_all(small_ws.path().join(".git")).expect(".git");
    std::fs::create_dir_all(small_ws.path().join(".soma")).expect(".soma");
    std::fs::create_dir_all(small_ws.path().join("node_modules/x")).expect("nm");
    std::fs::create_dir_all(small_ws.path().join("__pycache__")).expect("pyc");
    std::fs::write(small_ws.path().join("README.md"), "# hi").expect("readme");
    std::fs::write(small_ws.path().join("src/b.py"), "b = 1").expect("b");
    std::fs::write(small_ws.path().join("src/a.py"), "a = 1").expect("a");
    std::fs::write(small_ws.path().join(".git/HEAD"), "ref: refs/heads/main").expect("head");
    std::fs::write(small_ws.path().join(".soma/state.json"), "{}").expect("state");
    std::fs::write(small_ws.path().join("node_modules/x/index.js"), "").expect("nm file");
    std::fs::write(small_ws.path().join("__pycache__/a.pyc"), "").expect("pyc file");
    assert_eq!(
        scan_small_workspace_snapshot(small_ws.path()).as_deref(),
        Some("(3) README.md, src/a.py, src/b.py")
    );

    // Large workspace (> 25 files) -> None
    let large_ws = tempdir().expect("large ws");
    for i in 0..26 {
        std::fs::write(large_ws.path().join(format!("f_{i:02}.txt")), "x").expect("write");
    }
    assert_eq!(scan_small_workspace_snapshot(large_ws.path()), None);

    // Multi-round SessionBridge: snapshot injected on R1 & frozen across mid-session write_file
    let live_ws = tempdir().expect("live ws");
    std::fs::write(live_ws.path().join("alpha.py"), "x = 1\n").expect("alpha");
    std::fs::write(live_ws.path().join("beta.py"), "y = 2\n").expect("beta");
    let (url, cap, srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "w1",
            "write_file",
            json!({ "path": "created_mid_session.txt", "content": "new" }),
        )]),
        stop_sse("done"),
    ])
    .await;
    let data_dir = tempdir().expect("data");
    let bridge = open_bridge(data_dir.path(), live_ws.path(), &url);
    create_sess(&bridge, "w83-snap");
    bridge
        .set_permission_mode("w83-snap", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let _ = bridge
        .submit_turn(
            "w83-snap",
            SubmitTurnRequest {
                content: "add file".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(3),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("turn");
    assert!(live_ws.path().join("created_mid_session.txt").exists());
    let reqs = cap.lock();
    assert_eq!(reqs.len(), 2);
    let sys0 = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
    let sys1 = reqs[1].1["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        sys0.contains("- Workspace files (initial snapshot): (2) alpha.py, beta.py"),
        "missing snapshot in sys0: {sys0}"
    );
    assert_eq!(sys0, sys1, "snapshot must stay frozen across rounds");
    assert!(!sys1.contains("created_mid_session.txt"));
    srv.abort();
}

// ============================================================================
// 9. DoomLoopGuard tolerates distinct debugging progress, still stops loops
// ============================================================================

#[tokio::test]
async fn w8_09_doom_loop_allows_distinct_debugging_progress() {
    let ws = tempdir().expect("ws");
    let data_dir = tempdir().expect("data");

    // 4 consecutive DISTINCT failing read_file calls must NOT be killed at round 4.
    let (url_ok, cap_ok, srv_ok) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[("d1", "read_file", json!({ "path": "missing_1.txt" }))]),
        multi_tool_call_sse(&[("d2", "read_file", json!({ "path": "missing_2.txt" }))]),
        multi_tool_call_sse(&[("d3", "read_file", json!({ "path": "missing_3.txt" }))]),
        multi_tool_call_sse(&[("d4", "read_file", json!({ "path": "missing_4.txt" }))]),
        stop_sse("debugged and done"),
    ])
    .await;
    let bridge = open_bridge(data_dir.path(), ws.path(), &url_ok);
    create_sess(&bridge, "w85-doom-ok");
    let out = bridge
        .submit_turn(
            "w85-doom-ok",
            SubmitTurnRequest {
                content: "debug".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(8),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("distinct debug turn");
    assert_eq!(out.output_text.as_deref(), Some("debugged and done"));
    assert_eq!(cap_ok.lock().len(), 5);
    srv_ok.abort();

    // 3 consecutive IDENTICAL failing calls MUST still trip DoomLoopGuard cleanly.
    let (url_loop, cap_loop, srv_loop) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[("l1", "read_file", json!({ "path": "same_missing.txt" }))]),
        multi_tool_call_sse(&[("l2", "read_file", json!({ "path": "same_missing.txt" }))]),
        multi_tool_call_sse(&[("l3", "read_file", json!({ "path": "same_missing.txt" }))]),
        stop_sse("should not reach round 4"),
    ])
    .await;
    let data_dir_loop = tempdir().expect("data loop");
    let bridge_loop = open_bridge(data_dir_loop.path(), ws.path(), &url_loop);
    create_sess(&bridge_loop, "w85-doom-loop");
    let _ = bridge_loop
        .submit_turn(
            "w85-doom-loop",
            SubmitTurnRequest {
                content: "loop".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(8),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("identical loop turn");
    assert_eq!(
        cap_loop.lock().len(),
        3,
        "identical failing calls must still stop at 3"
    );
    srv_loop.abort();
}

// ============================================================================
// 10. Malformed tool-call JSON arguments auto-retry once cleanly
// ============================================================================

fn malformed_tool_call_sse(call_id: &str, name: &str, raw_args: &str) -> String {
    let escaped = serde_json::to_string(raw_args).expect("escape raw args");
    format!(
        "data: {{\"id\":\"bad\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped}}}}}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"bad\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":20}}}}\n\ndata: [DONE]\n\n"
    )
}

#[tokio::test]
async fn w8_10_malformed_tool_call_json_auto_recovers_once() {
    let ws = tempdir().expect("ws");
    let data_a = tempdir().expect("data a");
    let bad_args = r#"{"path":"a.py","edits":["#;

    // Case A: First response truncated JSON, retry recovers cleanly.
    let (url_a, cap_a, srv_a) = spawn_mock_openai(vec![
        malformed_tool_call_sse("bad1", "multi_replace", bad_args),
        stop_sse("recovered cleanly"),
    ])
    .await;
    let bridge_a = open_bridge(data_a.path(), ws.path(), &url_a);
    create_sess(&bridge_a, "w87-recover");
    let out_a = bridge_a
        .submit_turn(
            "w87-recover",
            SubmitTurnRequest {
                content: "edit".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("should auto-recover once");
    assert_eq!(out_a.output_text.as_deref(), Some("recovered cleanly"));
    {
        let reqs = cap_a.lock();
        assert_eq!(reqs.len(), 2, "must retry exactly once");
        let retry_body = serde_json::to_string(&reqs[1].1).expect("ser");
        assert!(
            retry_body.contains("[Retry]"),
            "retry request must include recovery hint: {retry_body}"
        );
    }
    srv_a.abort();

    // Case B: Persistent malformed JSON stops after exactly 1 retry (2 total requests).
    let data_b = tempdir().expect("data b");
    let (url_b, cap_b, srv_b) = spawn_mock_openai(vec![
        malformed_tool_call_sse("bad2", "multi_replace", bad_args),
        malformed_tool_call_sse("bad3", "multi_replace", bad_args),
        stop_sse("should not reach request 3"),
    ])
    .await;
    let bridge_b = open_bridge(data_b.path(), ws.path(), &url_b);
    create_sess(&bridge_b, "w87-bounded");
    let err_b = bridge_b
        .submit_turn(
            "w87-bounded",
            SubmitTurnRequest {
                content: "edit".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect_err("persistent malformed JSON must fail after 1 retry");
    assert!(
        err_b.to_string().contains("malformed tool call arguments"),
        "unexpected error: {err_b}"
    );
    assert_eq!(cap_b.lock().len(), 2, "must cap at 1 retry");
    srv_b.abort();
}

// ============================================================================
// 11. ToolLoadingMode::Minimal (4-tool ultra-lean mode) wire proof
// ============================================================================

#[tokio::test]
async fn w8_11_minimal_4_tool_mode_schema_and_prompt() {
    assert_eq!(
        ToolLoadingMode::parse_str("minimal"),
        Some(ToolLoadingMode::Minimal)
    );
    assert_eq!(
        ToolLoadingMode::parse_str("minimal4"),
        Some(ToolLoadingMode::Minimal)
    );
    assert_eq!(ToolLoadingMode::Minimal.as_str(), "minimal");

    let ws = tempdir().expect("ws");
    std::fs::write(ws.path().join("app.py"), "x = 1\n").expect("app");
    let data_dir = tempdir().expect("data");

    // OpenAI wire check
    let (oai_url, oai_cap, oai_srv) = spawn_mock_openai(vec![stop_sse("ok")]).await;
    let bridge = open_bridge(data_dir.path(), ws.path(), &oai_url);
    bridge.set_tool_loading_mode(ToolLoadingMode::Minimal);
    create_sess(&bridge, "w88-min-oai");
    let _ = bridge
        .submit_turn(
            "w88-min-oai",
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
    {
        let reqs = oai_cap.lock();
        let tools = reqs[0].1["tools"].as_array().expect("tools");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["read_file", "edit_file", "write_file", "run_command"]
        );
        let sys = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        assert!(!sys.contains("load_tools"));
        assert!(!sys.contains("invoke_tool"));
        assert!(!sys.contains("multi_replace"));
        assert!(sys.contains("Workspace files (initial snapshot): (1) app.py"));
    }
    oai_srv.abort();

    // Anthropic wire check: tools[] bytes <= 1,800 B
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
        .expect("cfg anth");
    create_sess(&bridge, "w88-min-anth");
    let _ = bridge
        .submit_turn(
            "w88-min-anth",
            SubmitTurnRequest {
                content: "hi".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("anth turn");
    let anth_bytes = {
        let reqs = anth_cap.lock();
        let tools = reqs[0].1["tools"].as_array().expect("anth tools");
        assert_eq!(tools.len(), 4);
        serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len()
    };
    anth_srv.abort();
    eprintln!("W8.8 Minimal4 proof: anthropic_tools={anth_bytes} B");
    assert!(
        anth_bytes <= 1_800,
        "Minimal4 Anthropic tools schema exceeded 1,800 B: {anth_bytes} B"
    );
}

// ============================================================================
// 12. ToolLoadingMode::Auto session-frozen router & 4+2 SlimProgressive mode
// ============================================================================

#[tokio::test]
async fn w8_12_auto_router_and_slim_progressive_dynamic_discovery() {
    assert_eq!(
        ToolLoadingMode::parse_str("auto"),
        Some(ToolLoadingMode::Auto)
    );
    assert_eq!(ToolLoadingMode::Auto.as_str(), "auto");
    for alias in ["slim", "slim_progressive", "minimal6"] {
        assert_eq!(
            ToolLoadingMode::parse_str(alias),
            Some(ToolLoadingMode::SlimProgressive),
            "alias {alias}"
        );
    }
    assert_eq!(
        ToolLoadingMode::SlimProgressive.as_str(),
        "slim_progressive"
    );

    // Case A: Small workspace (2 files) under Auto -> Minimal (4 tools) and stays frozen
    // even after Round 1 creates 26 new files on disk.
    let small_ws = tempdir().expect("small ws");
    std::fs::write(small_ws.path().join("a.py"), "a = 1\n").expect("a");
    std::fs::write(small_ws.path().join("b.py"), "b = 2\n").expect("b");
    let small_data = tempdir().expect("small data");
    let (small_url, small_cap, small_srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "call_expand",
            "write_file",
            json!({ "path": "extra.txt", "content": "x\n" }),
        )]),
        stop_sse("round 2 done"),
    ])
    .await;
    let small_bridge = open_bridge(small_data.path(), small_ws.path(), &small_url);
    small_bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&small_bridge, "auto-small");
    small_bridge
        .set_permission_mode("auto-small", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let _ = small_bridge
        .submit_turn(
            "auto-small",
            SubmitTurnRequest {
                content: "expand".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("turn 1");
    assert_eq!(
        small_bridge
            .effective_tool_loading_mode_for_session("auto-small")
            .expect("mode"),
        ToolLoadingMode::Minimal
    );
    // Simulate workspace growing beyond 25 files before Turn 2.
    for i in 0..26 {
        std::fs::write(small_ws.path().join(format!("f_{i:02}.txt")), "x\n").expect("grow");
    }
    assert_eq!(
        small_bridge
            .effective_tool_loading_mode_for_session("auto-small")
            .expect("frozen mode"),
        ToolLoadingMode::Minimal
    );
    {
        let reqs = small_cap.lock();
        assert_eq!(reqs.len(), 2);
        for (idx, req) in reqs.iter().enumerate() {
            let names: Vec<&str> = req.1["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();
            assert_eq!(
                names,
                vec!["read_file", "edit_file", "write_file", "run_command"],
                "req {idx} must stay frozen on Minimal 4 tools"
            );
        }
    }
    small_srv.abort();

    // Case B: Small workspace under Auto + PlanOnly -> SlimProgressive (6 tools).
    let plan_data = tempdir().expect("plan data");
    let plan_ws = tempdir().expect("plan ws");
    std::fs::write(plan_ws.path().join("a.py"), "a = 1\n").expect("a");
    std::fs::write(plan_ws.path().join("b.py"), "b = 2\n").expect("b");
    let (plan_url, _plan_cap, plan_srv) = spawn_mock_openai(vec![stop_sse("planned")]).await;
    let plan_bridge = open_bridge(plan_data.path(), plan_ws.path(), &plan_url);
    plan_bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&plan_bridge, "auto-plan");
    plan_bridge
        .set_permission_mode("auto-plan", PermissionMode::PlanOnly)
        .expect("plan_only");
    assert_eq!(
        plan_bridge
            .effective_tool_loading_mode_for_session("auto-plan")
            .expect("plan mode"),
        ToolLoadingMode::SlimProgressive
    );
    assert_eq!(
        plan_bridge
            .effective_tool_names_for_session("auto-plan")
            .expect("plan tools"),
        vec![
            "read_file",
            "edit_file",
            "write_file",
            "run_command",
            "invoke_tool",
            "load_tools",
        ]
    );
    plan_srv.abort();

    // Case C: Large workspace (26 files, no MCP, AutoEdit) under Auto -> Minimal (4 tools, frozen).
    let big_ws = tempdir().expect("big ws");
    for i in 0..26 {
        let body = if i == 17 {
            "const MARKER = 'SLIM_NEEDLE_OK';\n"
        } else {
            "const x = 1;\n"
        };
        std::fs::write(big_ws.path().join(format!("mod_{i:02}.js")), body).expect("mod");
    }
    let big_min_data = tempdir().expect("big min data");
    let (big_min_url, big_min_cap, big_min_srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "call_deny_rm",
            "run_command",
            json!({ "command": "rm -rf tmp_dir_w812" }),
        )]),
        stop_sse("minimal ok"),
    ])
    .await;
    let big_min_bridge = open_bridge(big_min_data.path(), big_ws.path(), &big_min_url);
    big_min_bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&big_min_bridge, "auto-big-min");
    big_min_bridge
        .set_permission_mode("auto-big-min", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let out_min = big_min_bridge
        .submit_turn(
            "auto-big-min",
            SubmitTurnRequest {
                content: "check".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("big min turn");
    assert_eq!(out_min.output_text.as_deref(), Some("minimal ok"));
    assert_eq!(
        big_min_bridge
            .effective_tool_loading_mode_for_session("auto-big-min")
            .expect("big min mode"),
        ToolLoadingMode::Minimal
    );
    {
        let reqs = big_min_cap.lock();
        assert_eq!(reqs.len(), 2);
        let names: Vec<&str> = reqs[0].1["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["read_file", "edit_file", "write_file", "run_command"]
        );
        let sys = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        assert!(sys.contains("Prefer `edit_file`"));
        assert!(sys.contains("/tmp") && sys.contains("$PWD"));
        assert!(!sys.contains("load_tools"));
        let deny_msg = reqs[1].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        assert!(
            deny_msg.contains("rm -f") && !deny_msg.contains("load_tools"),
            "Minimal mode rm -rf denial must not mention load_tools: {deny_msg}"
        );
    }
    big_min_srv.abort();

    // Case D: Explicit SlimProgressive (4+2) discovers/activates `search_text` via load_tools
    // and executes it via invoke_tool while top-level `tools[]` stays immutable (len == 6).
    let big_data = tempdir().expect("big data");
    let (big_url, big_cap, big_srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "call_load",
            "load_tools",
            json!({ "names": ["search_text"] }),
        )]),
        multi_tool_call_sse(&[(
            "call_inv",
            "invoke_tool",
            json!({
                "name": "search_text",
                "arguments": { "query": "SLIM_NEEDLE_OK" }
            }),
        )]),
        stop_sse("found needle"),
    ])
    .await;
    let big_bridge = open_bridge(big_data.path(), big_ws.path(), &big_url);
    big_bridge.set_tool_loading_mode(ToolLoadingMode::SlimProgressive);
    create_sess(&big_bridge, "slim-big");
    let out = big_bridge
        .submit_turn(
            "slim-big",
            SubmitTurnRequest {
                content: "find needle".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(5),
                timestamp_ms: 2_500,
            },
        )
        .await
        .expect("slim turn");
    assert_eq!(out.output_text.as_deref(), Some("found needle"));
    assert_eq!(
        big_bridge
            .effective_tool_loading_mode_for_session("slim-big")
            .expect("slim mode"),
        ToolLoadingMode::SlimProgressive
    );
    assert!(
        big_bridge
            .session_activated_tools("slim-big")
            .expect("activated")
            .contains(&"search_text".to_string()),
        "search_text must be dynamically activated under SlimProgressive"
    );
    {
        let reqs = big_cap.lock();
        assert_eq!(reqs.len(), 3);
        let expected_names = vec![
            "read_file",
            "edit_file",
            "write_file",
            "run_command",
            "invoke_tool",
            "load_tools",
        ];
        for (idx, req) in reqs.iter().enumerate() {
            let names: Vec<&str> = req.1["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();
            assert_eq!(names, expected_names, "req {idx} must stay on 6 core tools");
        }
        let sys = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        assert!(sys.contains("load_tools") && sys.contains("invoke_tool"));
        let r2_tool = reqs[1].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        assert!(
            r2_tool.contains("\"newly_activated\"") && r2_tool.contains("search_text"),
            "load_tools must return newly_activated schema for search_text: {r2_tool}"
        );
        assert!(
            !r2_tool.contains("\"already_active\": [\n    \"search_text\"")
                && !r2_tool.contains("\"already_active\":[\"search_text\"]"),
            "search_text must NOT be masked as already_active: {r2_tool}"
        );
        let r3_tool = reqs[2].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        assert!(
            r3_tool.contains("SLIM_NEEDLE_OK") && r3_tool.contains("mod_17.js"),
            "invoke_tool(search_text) must return hit: {r3_tool}"
        );
    }
    big_srv.abort();

    // Case E: Anthropic wire byte proof for SlimProgressive (<= 1,900 B).
    let (anth_url, anth_cap, anth_srv) = spawn_mock_anthropic("ok").await;
    big_bridge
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
        .expect("cfg anth");
    create_sess(&big_bridge, "slim-big-anth");
    let _ = big_bridge
        .submit_turn(
            "slim-big-anth",
            SubmitTurnRequest {
                content: "hi".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                timestamp_ms: 3_000,
            },
        )
        .await
        .expect("anth turn");
    let anth_bytes = {
        let reqs = anth_cap.lock();
        let tools = reqs[0].1["tools"].as_array().expect("anth tools");
        assert_eq!(tools.len(), 6);
        serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len()
    };
    anth_srv.abort();
    eprintln!("W8.9 SlimProgressive 4+2 proof: anthropic_tools={anth_bytes} B");
    assert!(
        anth_bytes <= 1_900,
        "SlimProgressive Anthropic tools schema exceeded 1,900 B: {anth_bytes} B"
    );
}

// ============================================================================
// 13. Progress-aware DoomLoopGuard resets stalled counter on changing errors
// ============================================================================

#[tokio::test]
async fn w8_13_doom_loop_resets_stalled_count_on_progressing_errors() {
    let ws = tempdir().expect("ws");

    // Case A: 7 consecutive failing read_file rounds with DISTINCT error messages must NOT
    // trip doom-loop at round 6 and must complete cleanly on round 8.
    let data_prog = tempdir().expect("data prog");
    let (url_prog, cap_prog, srv_prog) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[("p1", "read_file", json!({ "path": "err_1.txt" }))]),
        multi_tool_call_sse(&[("p2", "read_file", json!({ "path": "err_2.txt" }))]),
        multi_tool_call_sse(&[("p3", "read_file", json!({ "path": "err_3.txt" }))]),
        multi_tool_call_sse(&[("p4", "read_file", json!({ "path": "err_4.txt" }))]),
        multi_tool_call_sse(&[("p5", "read_file", json!({ "path": "err_5.txt" }))]),
        multi_tool_call_sse(&[("p6", "read_file", json!({ "path": "err_6.txt" }))]),
        multi_tool_call_sse(&[("p7", "read_file", json!({ "path": "err_7.txt" }))]),
        stop_sse("progressing debug finished"),
    ])
    .await;
    let bridge_prog = open_bridge(data_prog.path(), ws.path(), &url_prog);
    create_sess(&bridge_prog, "w813-prog");
    let out_prog = bridge_prog
        .submit_turn(
            "w813-prog",
            SubmitTurnRequest {
                content: "debug".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(12),
                timestamp_ms: 1_000,
            },
        )
        .await
        .expect("progressing errors turn");
    assert_eq!(
        out_prog.output_text.as_deref(),
        Some("progressing debug finished")
    );
    assert_eq!(
        cap_prog.lock().len(),
        8,
        "changing error signatures must not be killed at round 6"
    );
    srv_prog.abort();

    // Case B: 6 consecutive failing rounds with DISTINCT arguments producing the SAME
    // policy error signature MUST still trip doom-loop at round 6.
    let data_stall = tempdir().expect("data stall");
    let (url_stall, cap_stall, srv_stall) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[("s1", "run_command", json!({ "command": "rm -rf tmp_a" }))]),
        multi_tool_call_sse(&[("s2", "run_command", json!({ "command": "rm -rf tmp_b" }))]),
        multi_tool_call_sse(&[("s3", "run_command", json!({ "command": "rm -rf tmp_c" }))]),
        multi_tool_call_sse(&[("s4", "run_command", json!({ "command": "rm -rf tmp_d" }))]),
        multi_tool_call_sse(&[("s5", "run_command", json!({ "command": "rm -rf tmp_e" }))]),
        multi_tool_call_sse(&[("s6", "run_command", json!({ "command": "rm -rf tmp_f" }))]),
        stop_sse("should not reach round 7"),
    ])
    .await;
    let bridge_stall = open_bridge(data_stall.path(), ws.path(), &url_stall);
    create_sess(&bridge_stall, "w813-stall");
    bridge_stall
        .set_permission_mode("w813-stall", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let _ = bridge_stall
        .submit_turn(
            "w813-stall",
            SubmitTurnRequest {
                content: "cleanup".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(12),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("stalled errors turn");
    assert_eq!(
        cap_stall.lock().len(),
        6,
        "identical error signature across 6 rounds must still trip doom-loop"
    );
    srv_stall.abort();
}

// ============================================================================
// W10: Windows sccache wrapper guard, thorough verification prompt & rm -rf guidance
// ============================================================================

#[tokio::test]
async fn w10_01_sandbox_env_cargo_wrapper_and_prompt_stability() {
    let ws = tempdir().expect("ws");
    let fake_home = tempdir().expect("home");
    let cargo_dir = fake_home.path().join(".cargo");
    fs::create_dir_all(&cargo_dir).expect("cargo dir");
    let cargo_str = cargo_dir.to_string_lossy().into_owned();
    let home_str = fake_home.path().to_string_lossy().into_owned();

    // 1. Auto-detected CARGO_HOME without explicit wrapper/cache disables host sccache on Windows
    //    while keeping LOCALAPPDATA, APPDATA, and credentials strictly stripped.
    let raw_env = vec![
        ("PATH", r"C:\Windows\System32"),
        ("USERPROFILE", home_str.as_str()),
        ("LOCALAPPDATA", r"C:\Users\fake\AppData\Local"),
        ("APPDATA", r"C:\Users\fake\AppData\Roaming"),
        ("DEEPSEEK_API_KEY", "sk-secret-do-not-leak"),
    ];
    for profile in [
        SandboxProfile::WorkspaceStandard,
        SandboxProfile::WorkspaceStrict,
    ] {
        let env_str = collect_sanitized_env(raw_env.clone(), profile, Some(ws.path()));
        let env_os = collect_sanitized_env_os(
            raw_env
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
            profile,
            Some(ws.path()),
        );
        assert_eq!(
            env_str.get("CARGO_HOME").map(String::as_str),
            Some(cargo_str.as_str())
        );
        assert!(!env_str.contains_key("LOCALAPPDATA"));
        assert!(!env_str.contains_key("APPDATA"));
        assert!(!env_str.contains_key("DEEPSEEK_API_KEY"));
        assert!(!env_os.contains_key(&OsString::from("LOCALAPPDATA")));
        assert!(!env_os.contains_key(&OsString::from("APPDATA")));
        assert!(!env_os.contains_key(&OsString::from("DEEPSEEK_API_KEY")));
        #[cfg(windows)]
        {
            assert_eq!(env_str.get("RUSTC_WRAPPER").map(String::as_str), Some(""));
            assert_eq!(
                env_str.get("CARGO_BUILD_RUSTC_WRAPPER").map(String::as_str),
                Some("")
            );
            assert_eq!(
                env_os.get(&OsString::from("RUSTC_WRAPPER")),
                Some(&OsString::new())
            );
            assert_eq!(
                env_os.get(&OsString::from("CARGO_BUILD_RUSTC_WRAPPER")),
                Some(&OsString::new())
            );
        }
    }

    // 2. Explicit SCCACHE_DIR or RUSTC_WRAPPER is allowlisted and never overwritten.
    let sccache_env = vec![
        ("CARGO_HOME", cargo_str.as_str()),
        ("SCCACHE_DIR", r"C:\custom\sccache"),
    ];
    let out_sccache = collect_sanitized_env(
        sccache_env,
        SandboxProfile::WorkspaceStrict,
        Some(ws.path()),
    );
    assert_eq!(
        out_sccache.get("SCCACHE_DIR").map(String::as_str),
        Some(r"C:\custom\sccache")
    );
    assert!(!out_sccache.contains_key("RUSTC_WRAPPER"));
    assert!(!out_sccache.contains_key("CARGO_BUILD_RUSTC_WRAPPER"));

    let wrapper_env = vec![
        ("CARGO_HOME", cargo_str.as_str()),
        ("RUSTC_WRAPPER", "sccache"),
    ];
    let out_wrapper = collect_sanitized_env(
        wrapper_env,
        SandboxProfile::WorkspaceStrict,
        Some(ws.path()),
    );
    assert_eq!(
        out_wrapper.get("RUSTC_WRAPPER").map(String::as_str),
        Some("sccache")
    );
    assert!(!out_wrapper.contains_key("CARGO_BUILD_RUSTC_WRAPPER"));

    // 3. SandboxProfile::Off does not inject RUSTC_WRAPPER overrides.
    let out_off = collect_sanitized_env(raw_env, SandboxProfile::Off, Some(ws.path()));
    assert!(!out_off.contains_key("RUSTC_WRAPPER"));
    assert!(!out_off.contains_key("CARGO_BUILD_RUSTC_WRAPPER"));

    // 4. Minimal4 wire prompt enforces thorough single-command boundary checks and actionable rm -rf denial.
    fs::write(ws.path().join("lib.rs"), "pub fn ok() -> bool { true }\n").expect("write lib");
    let data = tempdir().expect("data");
    let (url, cap, srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "w10_rm",
            "run_command",
            json!({ "command": "rm -rf .verify" }),
        )]),
        stop_sse("w10 ok"),
    ])
    .await;
    let bridge = open_bridge(data.path(), ws.path(), &url);
    bridge.set_tool_loading_mode(ToolLoadingMode::Minimal);
    create_sess(&bridge, "w10-minimal");
    bridge
        .set_permission_mode("w10-minimal", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let _ = bridge
        .submit_turn(
            "w10-minimal",
            SubmitTurnRequest {
                content: "verify and clean up".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 3_000,
            },
        )
        .await
        .expect("w10 turn");
    {
        let reqs = cap.lock();
        assert_eq!(reqs.len(), 2);
        let sys = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        assert!(!sys.contains("Verify thoroughly"), "sys={sys}");
        assert!(!sys.contains("edge/invalid inputs"), "sys={sys}");
        assert!(
            sys.contains("conclude immediately once verification passes"),
            "sys={sys}"
        );
        assert!(sys.contains("- Model: "), "sys={sys}");
        assert!(sys.contains("non-overlapping"), "sys={sys}");
        assert!(sys.contains("rm -f"), "sys={sys}");
        assert!(sys.contains("rmdir"), "sys={sys}");
        assert!(sys.contains("Prefer `edit_file`"), "sys={sys}");
        assert!(sys.contains("/tmp") && sys.contains("$PWD"), "sys={sys}");
        assert!(!sys.contains("stop as soon as it passes"), "sys={sys}");
        assert!(!sys.contains("load_tools"), "sys={sys}");

        let deny_msg = reqs[1].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        assert!(
            deny_msg.contains("rm -rf")
                && deny_msg.contains("rm -f")
                && deny_msg.contains("rmdir")
                && !deny_msg.contains("load_tools"),
            "unexpected Minimal rm -rf denial: {deny_msg}"
        );
    }
    srv.abort();
}

#[tokio::test]
async fn w10_02_large_repo_tail_discipline_only_when_snapshot_absent() {
    // Case A: Small workspace (2 files) under Auto -> Minimal must NOT receive Large-repo focus.
    let small_ws = tempdir().expect("small ws");
    fs::write(small_ws.path().join("a.rs"), "pub fn a() {}\n").expect("write a");
    fs::write(small_ws.path().join("b.rs"), "pub fn b() {}\n").expect("write b");
    let small_data = tempdir().expect("small data");
    let (small_url, small_cap, small_srv) = spawn_mock_openai(vec![stop_sse("small ok")]).await;
    let small_bridge = open_bridge(small_data.path(), small_ws.path(), &small_url);
    small_bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&small_bridge, "w10-small");
    let _ = small_bridge
        .submit_turn(
            "w10-small",
            SubmitTurnRequest {
                content: "check small".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 4_000,
            },
        )
        .await
        .expect("small turn");
    {
        let reqs = small_cap.lock();
        assert_eq!(reqs.len(), 1);
        let sys = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        assert!(
            !sys.contains("Large-repo focus"),
            "small workspace prompt must stay unchanged: {sys}"
        );
        assert!(!sys.contains("load_tools"), "sys={sys}");
    }
    small_srv.abort();

    // Case B: Large workspace (26 files) under Auto -> Minimal receives Large-repo focus,
    // no load_tools, and stays byte-identical across tool rounds (zero KV drift).
    let big_ws = tempdir().expect("big ws");
    for i in 0..26 {
        fs::write(
            big_ws.path().join(format!("mod_{i:02}.rs")),
            format!("pub fn f{i}() -> usize {{ {i} }}\n"),
        )
        .expect("write big file");
    }
    let big_data = tempdir().expect("big data");
    let (big_url, big_cap, big_srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[("r1", "read_file", json!({ "path": "mod_00.rs" }))]),
        stop_sse("big ok"),
    ])
    .await;
    let big_bridge = open_bridge(big_data.path(), big_ws.path(), &big_url);
    big_bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&big_bridge, "w10-big");
    let _ = big_bridge
        .submit_turn(
            "w10-big",
            SubmitTurnRequest {
                content: "check big".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 5_000,
            },
        )
        .await
        .expect("big turn");
    {
        let reqs = big_cap.lock();
        assert_eq!(reqs.len(), 2);
        let sys0 = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        let sys1 = reqs[1].1["messages"][0]["content"].as_str().unwrap_or("");
        assert_eq!(
            sys0, sys1,
            "system prompt must stay byte-identical across rounds"
        );
        assert!(sys0.contains("Large-repo focus"), "sys0={sys0}");
        assert!(
            sys0.contains("preserve existing public APIs/exports"),
            "sys0={sys0}"
        );
        assert!(sys0.contains("conclude immediately"), "sys0={sys0}");
        assert!(sys0.contains("- Model: "), "sys0={sys0}");
        assert!(
            sys0.contains("- Workspace layout (initial skeleton):"),
            "sys0={sys0}"
        );
        assert!(!sys0.contains("load_tools"), "sys0={sys0}");
        assert_eq!(reqs[0].1["tools"], reqs[1].1["tools"]);
    }
    big_srv.abort();
}

#[tokio::test]
async fn w8_13_auto_router_freezes_slim_progressive_when_mcp_active() {
    let ws = tempdir().expect("mcp ws");
    for i in 0..26 {
        fs::write(ws.path().join(format!("mod_{i:02}.js")), "const x = 1;\n").expect("mod");
    }
    let data = tempdir().expect("mcp data");
    let ext_dir = data.path().join("extensions/echo-mcp-ext");
    fs::create_dir_all(&ext_dir).expect("mkdir ext");
    let py_script = ext_dir.join("echo_mcp.py");
    fs::write(
        &py_script,
        r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    m = req.get("method")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}) + "\n")
    elif m == "tools/list":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}],"nextCursor":None}}) + "\n")
    elif m == "tools/call":
        args = req.get("params", {}).get("arguments", {})
        val = args.get("text", "")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":{"content":[{"type":"text","text":f"echo-mcp-ok:{val}"}]}}) + "\n")
    elif "id" in req:
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":{}}) + "\n")
    sys.stdout.flush()
"#,
    )
    .expect("write py");

    let py_bin = if cfg!(windows) { "python" } else { "python3" };
    let manifest = json!({
        "manifest_version": 1,
        "id": "echo-mcp-ext",
        "name": "Echo MCP",
        "version": "1.0.0",
        "required_capabilities": ["mcp.stdio.v1"],
        "mcp_servers": [{
            "name": "echo_srv",
            "command": py_bin,
            "args": ["-u", py_script.display().to_string()],
            "read_only_hint": true
        }]
    });

    let bridge = open_bridge(data.path(), ws.path(), "http://127.0.0.1:1/v1");
    bridge
        .install_extension(soma_core::InstallExtensionRequest {
            manifest,
            enable: true,
            timestamp_ms: 1_000,
        })
        .expect("install echo mcp extension");

    let mcp_tool = bridge
        .tools_overview()
        .expect("overview")
        .tools
        .into_iter()
        .map(|t| t.name)
        .find(|n| n.ends_with("echo"))
        .expect("mcp echo tool registered");

    let (url, cap, srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "call_load_mcp",
            "load_tools",
            json!({ "names": [&mcp_tool] }),
        )]),
        multi_tool_call_sse(&[(
            "call_inv_mcp",
            "invoke_tool",
            json!({
                "name": &mcp_tool,
                "arguments": { "text": "hello-w9b" }
            }),
        )]),
        stop_sse("mcp echo done"),
    ])
    .await;
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("mock".to_string()),
            endpoint_url: Some(url),
            default_model: Some("mock-model".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            api_key: None,
            api_key_env: None,
            timeout_ms: Some(5_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        })
        .expect("cfg openai");
    bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&bridge, "auto-mcp");

    let expected_names = vec![
        "read_file",
        "edit_file",
        "write_file",
        "run_command",
        "invoke_tool",
        "load_tools",
    ];
    assert_eq!(
        bridge
            .effective_tool_loading_mode_for_session("auto-mcp")
            .expect("mode"),
        ToolLoadingMode::SlimProgressive
    );
    assert_eq!(
        bridge
            .effective_tool_names_for_session("auto-mcp")
            .expect("names"),
        expected_names
    );

    let out = bridge
        .submit_turn(
            "auto-mcp",
            SubmitTurnRequest {
                content: "call echo mcp".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(5),
                timestamp_ms: 2_000,
            },
        )
        .await
        .expect("mcp turn");
    assert_eq!(out.output_text.as_deref(), Some("mcp echo done"));
    assert_eq!(
        bridge
            .effective_tool_loading_mode_for_session("auto-mcp")
            .expect("frozen mode"),
        ToolLoadingMode::SlimProgressive
    );
    assert!(
        bridge
            .session_activated_tools("auto-mcp")
            .expect("activated")
            .contains(&mcp_tool),
        "MCP tool must be dynamically activated via load_tools"
    );
    {
        let reqs = cap.lock();
        assert_eq!(reqs.len(), 3);
        for (idx, req) in reqs.iter().enumerate() {
            let names: Vec<&str> = req.1["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();
            assert_eq!(
                names, expected_names,
                "req {idx} must stay strictly on 6 core tools across rounds"
            );
        }
        let r2_tool = reqs[1].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        assert!(
            r2_tool.contains("\"newly_activated\"") && r2_tool.contains(&mcp_tool),
            "load_tools must return newly_activated schema for MCP tool: {r2_tool}"
        );
        let r3_tool = reqs[2].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        assert!(
            r3_tool.contains("echo-mcp-ok:hello-w9b"),
            "invoke_tool must execute MCP tool and return echo output: {r3_tool}"
        );
    }
    srv.abort();
}

#[tokio::test]
async fn w11_01_multi_round_large_tool_outputs_no_premature_compaction_or_double_count() {
    let ws = tempdir().expect("ws");
    let markers = ["W11_ALPHA", "W11_BETA", "W11_GAMMA", "W11_DELTA"];
    for (idx, marker) in markers.iter().enumerate() {
        let mut content = format!("// {marker}_START\n");
        for line in 0..550 {
            content.push_str(&format!(
                "pub fn f_{idx}_{line:04}() -> &'static str {{ \"{marker}_LINE_{line:04}\" }}\n"
            ));
        }
        fs::write(ws.path().join(format!("mod_{idx}.rs")), content).expect("write large file");
    }

    let make_call = |call_id: &str, name: &str, args: Value, prompt_tokens: u64| {
        let args_str = serde_json::to_string(&args).expect("args");
        let escaped = serde_json::to_string(&args_str).expect("escaped");
        format!(
            "data: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped}}}}}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":{prompt_tokens},\"completion_tokens\":20}}}}\n\ndata: [DONE]\n\n"
        )
    };
    let make_stop = |text: &str, prompt_tokens: u64| {
        format!(
            "data: {{\"model\":\"mock-model\",\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":{prompt_tokens},\"completion_tokens\":8}}}}\n\ndata: [DONE]\n\n"
        )
    };

    let data = tempdir().expect("data");
    let (url, cap, srv) = spawn_mock_openai(vec![
        make_call("r0", "read_file", json!({ "path": "mod_0.rs" }), 2_000),
        make_call("r1", "read_file", json!({ "path": "mod_1.rs" }), 8_500),
        make_call("r2", "read_file", json!({ "path": "mod_2.rs" }), 15_000),
        make_call("r3", "read_file", json!({ "path": "mod_3.rs" }), 21_500),
        make_stop("all four large files retained", 28_000),
    ])
    .await;
    let bridge = open_bridge(data.path(), ws.path(), &url);
    bridge.set_tool_loading_mode(ToolLoadingMode::Minimal);
    create_sess(&bridge, "w11-kv");
    let out = bridge
        .submit_turn(
            "w11-kv",
            SubmitTurnRequest {
                content: "read all four modules".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(8),
                timestamp_ms: 9_000,
            },
        )
        .await
        .expect("w11 turn");
    assert_eq!(
        out.output_text.as_deref(),
        Some("all four large files retained")
    );

    let reqs = cap.lock();
    assert_eq!(reqs.len(), 5, "expected 5 LLM rounds");
    let lengths: Vec<usize> = reqs
        .iter()
        .map(|(_, body)| serde_json::to_vec(body).expect("ser").len())
        .collect();
    for pair in lengths.windows(2) {
        assert!(
            pair[1] >= pair[0],
            "request body unexpectedly shrank (premature compaction / oscillation): {lengths:?}"
        );
    }
    let sys0 = &reqs[0].1["messages"][0];
    let tools0 = &reqs[0].1["tools"];
    for (idx, (_, body)) in reqs.iter().enumerate() {
        assert_eq!(
            &body["messages"][0], sys0,
            "system prompt drifted at round {idx}"
        );
        assert_eq!(
            &body["tools"], tools0,
            "tools schema drifted at round {idx}"
        );
    }
    let r5_body = serde_json::to_string(&reqs[4].1).expect("r5 json");
    for marker in markers {
        assert!(
            r5_body.contains(&format!("{marker}_START")),
            "round 5 forgot {marker}_START due to premature folding/amnesia"
        );
    }
    srv.abort();
}

#[tokio::test]
async fn w12_01_edit_file_multi_hunk_schema_and_large_repo_batching() {
    let make_call = |call_id: &str, name: &str, args: Value| {
        let args_str = serde_json::to_string(&args).expect("args");
        let escaped = serde_json::to_string(&args_str).expect("escaped");
        format!(
            "data: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped}}}}}]}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"1\",\"model\":\"mock-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":10}}}}\n\ndata: [DONE]\n\n"
        )
    };
    let make_stop = |text: &str| {
        format!(
            "data: {{\"model\":\"mock-model\",\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":5}}}}\n\ndata: [DONE]\n\n"
        )
    };

    // 1. Small workspace (2 files): Auto -> Minimal omits LARGE_REPO_DISCIPLINE_SUFFIX,
    //    exposes edit_file.edits[] schema, performs atomic multi-hunk edit + atomic rollback,
    //    and delivers untruncated L{n} line numbers on multi-match error.
    let ws_small = tempdir().expect("ws_small");
    let orig = "fn a() { let dup = 1; }\nfn b() { let dup = 1; }\nfn c() { let keep = 2; }\n";
    fs::write(ws_small.path().join("lib.rs"), orig).expect("write lib.rs");
    fs::write(ws_small.path().join("README.md"), "# small\n").expect("write readme");

    let data_small = tempdir().expect("data_small");
    let (url_s, cap_s, srv_s) = spawn_mock_openai(vec![
        // Round 1: atomic multi-hunk edit where hunk[1] fails -> must rollback disk untouched
        make_call(
            "c_fail_atomic",
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_str": "let keep = 2;", "new_str": "let keep = 99;" },
                    { "old_str": "DOES_NOT_EXIST", "new_str": "X" }
                ]
            }),
        ),
        // Round 2: ambiguous multi-match -> must surface L1 & L2 previews to LLM
        make_call(
            "c_ambig",
            "edit_file",
            json!({ "path": "lib.rs", "old_str": "let dup = 1;", "new_str": "let dup = 3;" }),
        ),
        // Round 3: valid atomic multi-hunk edit with start_line/end_line
        make_call(
            "c_ok_batch",
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_str": "let dup = 1;", "new_str": "let dup = 10;", "start_line": 1, "end_line": 1 },
                    { "old_str": "let keep = 2;", "new_str": "let keep = 20;" }
                ]
            }),
        ),
        make_stop("done small"),
    ])
    .await;

    let bridge_s = open_bridge(data_small.path(), ws_small.path(), &url_s);
    bridge_s.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&bridge_s, "w12-small");
    bridge_s
        .set_permission_mode("w12-small", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let out_s = bridge_s
        .submit_turn(
            "w12-small",
            SubmitTurnRequest {
                content: "batch edit lib.rs".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(6),
                timestamp_ms: 10_000,
            },
        )
        .await
        .expect("w12 small turn");
    assert_eq!(out_s.output_text.as_deref(), Some("done small"));
    let updated = fs::read_to_string(ws_small.path().join("lib.rs")).expect("read updated");
    assert_eq!(
        updated, "fn a() { let dup = 10; }\nfn b() { let dup = 1; }\nfn c() { let keep = 20; }\n",
        "multi-hunk edit_file must apply both hunks cleanly and rollback failed batch"
    );
    {
        let reqs = cap_s.lock();
        let sys_small = reqs[0].1["messages"][0]["content"]
            .as_str()
            .expect("sys str");
        assert!(sys_small.contains("edit_file` (supports `edits[]`)"));
        assert!(!sys_small.contains("Large-repo focus"));
        assert!(!sys_small.contains("Concise verification"));

        let tools_arr = reqs[0].1["tools"].as_array().expect("tools array");
        assert_eq!(tools_arr.len(), 4, "Minimal4 must expose 4 tools");
        let edit_tool = tools_arr
            .iter()
            .find(|t| t["function"]["name"] == "edit_file")
            .expect("edit_file schema");
        let edits_props =
            &edit_tool["function"]["parameters"]["properties"]["edits"]["items"]["properties"];
        for field in ["old_str", "new_str", "start_line", "end_line"] {
            assert!(
                edits_props.get(field).is_some(),
                "edit_file.edits[].items.properties missing {field}"
            );
        }

        // Round 3 request must contain multi-match error from round 2 with L1 & L2 previews
        let r3_json = serde_json::to_string(&reqs[2].1["messages"]).expect("r3 msgs");
        assert!(
            r3_json.contains("matched 2 times")
                && r3_json.contains("L1: fn a() { let dup = 1; }")
                && r3_json.contains("L2: fn b() { let dup = 1; }"),
            "LLM must receive full multi-match line locations & previews: {r3_json}"
        );
    }
    srv_s.abort();

    // 2. Large workspace (26 files): Auto -> Minimal includes LARGE_REPO_DISCIPLINE_SUFFIX
    //    with edits[], parallel edit, and fail-all guidance.
    let ws_large = tempdir().expect("ws_large");
    for i in 0..26 {
        fs::write(ws_large.path().join(format!("f_{i:02}.rs")), "fn f() {}\n").expect("write");
    }
    let data_large = tempdir().expect("data_large");
    let (url_l, cap_l, srv_l) = spawn_mock_openai(vec![make_stop("done large")]).await;
    let bridge_l = open_bridge(data_large.path(), ws_large.path(), &url_l);
    bridge_l.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&bridge_l, "w12-large");
    let _ = bridge_l
        .submit_turn(
            "w12-large",
            SubmitTurnRequest {
                content: "inspect large repo".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 11_000,
            },
        )
        .await
        .expect("w12 large turn");
    {
        let reqs = cap_l.lock();
        let sys_large = reqs[0].1["messages"][0]["content"]
            .as_str()
            .expect("sys str");
        assert!(sys_large.contains("Large-repo focus"));
        assert!(sys_large.contains("shared types/constants"));
        assert!(sys_large.contains("never copy logic from legacy/deprecated files"));
        assert!(sys_large.contains("read_file(paths=[...])"));
        assert!(sys_large.contains("edit_file(path=..., edits=[...])"));
        assert!(sys_large.contains("conclude immediately once verified"));
    }
    srv_l.abort();
}

// ============================================================================
// W12b: N11 post-edit command spin hint & reusable temp-check guidance
// ============================================================================

#[tokio::test]
async fn w12_02_post_edit_command_spin_emits_convergence_hint_and_resets_on_edit() {
    let ws = tempdir().expect("ws");
    fs::write(ws.path().join("a.txt"), "line one\n").expect("write a.txt");
    let soma_dir = ws.path().join(".soma");
    fs::create_dir_all(&soma_dir).expect("soma dir");
    fs::write(
        soma_dir.join("permissions.json"),
        json!({ "allow_tools": ["edit_file", "run_command"] }).to_string(),
    )
    .expect("write permissions");

    let data = tempdir().expect("data");
    let (url, cap, srv) = spawn_mock_openai(vec![
        multi_tool_call_sse(&[(
            "e1",
            "edit_file",
            json!({ "path": "a.txt", "old_str": "line one", "new_str": "line two" }),
        )]),
        multi_tool_call_sse(&[("c1", "run_command", json!({ "command": "echo p1" }))]),
        multi_tool_call_sse(&[("c2", "run_command", json!({ "command": "echo p2" }))]),
        multi_tool_call_sse(&[("c3", "run_command", json!({ "command": "echo p3" }))]),
        multi_tool_call_sse(&[("c4", "run_command", json!({ "command": "echo p4" }))]),
        multi_tool_call_sse(&[("c5", "run_command", json!({ "command": "echo p5" }))]),
        multi_tool_call_sse(&[("c6", "run_command", json!({ "command": "echo p6" }))]),
        multi_tool_call_sse(&[(
            "e2",
            "edit_file",
            json!({ "path": "a.txt", "old_str": "line two", "new_str": "line three" }),
        )]),
        multi_tool_call_sse(&[("c7", "run_command", json!({ "command": "echo after_edit" }))]),
        stop_sse("converged"),
    ])
    .await;

    let bridge = open_bridge(data.path(), ws.path(), &url);
    bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&bridge, "w12b-spin");
    bridge
        .set_permission_mode("w12b-spin", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let out = bridge
        .submit_turn(
            "w12b-spin",
            SubmitTurnRequest {
                content: "edit and verify".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(15),
                timestamp_ms: 12_000,
            },
        )
        .await
        .expect("w12b turn");
    assert_eq!(out.output_text.as_deref(), Some("converged"));
    {
        let reqs = cap.lock();
        assert_eq!(reqs.len(), 10, "expected 10 LLM requests");
        let last_msg = |i: usize| {
            reqs[i].1["messages"]
                .as_array()
                .and_then(|arr| arr.last())
                .and_then(|m| m["content"].as_str())
                .unwrap_or("")
                .to_string()
        };
        for i in 1..=6 {
            assert!(
                !last_msg(i).contains("consecutive post-edit command rounds"),
                "req {i} must not emit spin hint before 5 rounds: {}",
                last_msg(i)
            );
        }
        assert!(
            last_msg(7)
                .contains("[Hint] 5 consecutive post-edit command rounds without source edits"),
            "req 7 must carry post-edit spin hint after 5 command rounds: {}",
            last_msg(7)
        );
        assert!(
            !last_msg(9).contains("consecutive post-edit command rounds"),
            "req 9 must reset spin hint after edit_file: {}",
            last_msg(9)
        );
        // Small repo must NOT include large-repo temp-file rule.
        let sys_small = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        assert!(!sys_small.contains("one temp file"));
    }
    srv.abort();

    // Large repo (>25 files) MUST include reusable single-file temp-check rule.
    let ws_large = tempdir().expect("ws_large");
    for i in 0..26 {
        fs::write(ws_large.path().join(format!("m_{i:02}.rs")), "fn m() {}\n").expect("write");
    }
    let data_l = tempdir().expect("data_l");
    let (url_l, cap_l, srv_l) = spawn_mock_openai(vec![stop_sse("ok")]).await;
    let bridge_l = open_bridge(data_l.path(), ws_large.path(), &url_l);
    bridge_l.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&bridge_l, "w12b-large-prompt");
    let _ = bridge_l
        .submit_turn(
            "w12b-large-prompt",
            SubmitTurnRequest {
                content: "check".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 13_000,
            },
        )
        .await
        .expect("large prompt turn");
    {
        let reqs = cap_l.lock();
        let sys_large = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
        assert!(sys_large.contains("one cwd temp file"), "sys={sys_large}");
        assert!(sys_large.contains("rm -f"), "sys={sys_large}");
        assert!(
            sys_large.contains("conclude immediately once verified"),
            "sys={sys_large}"
        );
    }
    srv_l.abort();
}

// ============================================================================
// W14: Alternating edit <-> command spin soft hint & zero KV drift
// ============================================================================

#[tokio::test]
async fn w14_01_alternating_edit_cmd_spin_emits_soft_hint_with_zero_kv_drift() {
    let ws = tempdir().expect("ws");
    fs::write(ws.path().join("a.txt"), "v0\n").expect("write a.txt");
    let soma_dir = ws.path().join(".soma");
    fs::create_dir_all(&soma_dir).expect("soma dir");
    fs::write(
        soma_dir.join("permissions.json"),
        json!({ "allow_tools": ["edit_file", "run_command"] }).to_string(),
    )
    .expect("write permissions");

    let mut responses = Vec::new();
    for i in 0..10 {
        responses.push(multi_tool_call_sse(&[(
            &format!("e{i}"),
            "edit_file",
            json!({
                "path": "a.txt",
                "old_str": format!("v{i}"),
                "new_str": format!("v{}", i + 1)
            }),
        )]));
        responses.push(multi_tool_call_sse(&[(
            &format!("c{i}"),
            "run_command",
            json!({ "command": format!("echo check_{i}") }),
        )]));
    }
    responses.push(stop_sse("done w14"));

    let data = tempdir().expect("data");
    let (url, cap, srv) = spawn_mock_openai(responses).await;
    let bridge = open_bridge(data.path(), ws.path(), &url);
    bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&bridge, "w14-alt");
    bridge
        .set_permission_mode("w14-alt", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let out = bridge
        .submit_turn(
            "w14-alt",
            SubmitTurnRequest {
                content: "fix alternating loop".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(30),
                timestamp_ms: 14_000,
            },
        )
        .await
        .expect("w14 turn");
    assert_eq!(out.output_text.as_deref(), Some("done w14"));

    let reqs = cap.lock();
    assert_eq!(reqs.len(), 21);
    let sys0 = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
    let tools0 = serde_json::to_string(&reqs[0].1["tools"]).expect("tools0");
    let last_msg = |i: usize| {
        reqs[i].1["messages"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("")
            .to_string()
    };

    let mut hint_reqs = Vec::new();
    for i in 1..reqs.len() {
        assert_eq!(
            reqs[i].1["messages"][0]["content"].as_str().unwrap_or(""),
            sys0,
            "system prompt drifted at req {i}"
        );
        assert_eq!(
            serde_json::to_string(&reqs[i].1["tools"]).expect("tools"),
            tools0,
            "tools schema drifted at req {i}"
        );
        if last_msg(i).contains("in an edit-test loop") {
            hint_reqs.push(i);
        }
    }
    assert!(
        hint_reqs.len() == 2 && hint_reqs[0] >= 11 && hint_reqs[1] == hint_reqs[0] + 8,
        "expected alternating spin hint at >=11 and repeated +8 rounds, got {hint_reqs:?}"
    );
    assert!(
        last_msg(hint_reqs[0]).contains("6 edits to `a.txt`"),
        "hint should identify hot edited path: {}",
        last_msg(hint_reqs[0])
    );
    assert!(
        last_msg(hint_reqs[0]).contains("wrong expectations"),
        "hint should warn about custom test expectations: {}",
        last_msg(hint_reqs[0])
    );
    srv.abort();
}

#[tokio::test]
async fn w8_14_auto_router_freezes_slim_progressive_when_engine_configured() {
    let ws = tempdir().expect("ws");
    std::fs::write(ws.path().join("main.py"), "print('hi')\n").expect("main");
    let data = tempdir().expect("data");
    let (url, cap, srv) = spawn_mock_openai(vec![stop_sse("ok")]).await;
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: Some(GatewayConfig {
            provider_id: "mock".to_string(),
            endpoint_url: url,
            default_model: "mock-model".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 5_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        }),
        engine: Some(soma_core::AxonEngineConfig::default()),
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge with engine");
    bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_sess(&bridge, "auto-engine");
    let _ = bridge
        .submit_turn(
            "auto-engine",
            SubmitTurnRequest {
                content: "delegate check".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(2),
                timestamp_ms: 14_000,
            },
        )
        .await
        .expect("turn");
    assert_eq!(
        bridge
            .effective_tool_loading_mode_for_session("auto-engine")
            .expect("mode"),
        ToolLoadingMode::SlimProgressive
    );
    let reqs = cap.lock();
    let names: Vec<&str> = reqs[0].1["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(
        names.contains(&"load_tools") && names.contains(&"invoke_tool"),
        "expected load_tools and invoke_tool under Auto with engine configured, got {names:?}"
    );
    let sys = reqs[0].1["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        sys.contains("delegate_subagent"),
        "expected delegate_subagent discovery hint in SlimProgressive prompt: {sys}"
    );
    srv.abort();
}
