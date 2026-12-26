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
use soma_core::sandbox::{
    ManagedSandboxConfig, SandboxProfile, SandboxViolationKind,
    build_sandboxed_command_with_env_and_shell, prepare_sandboxed_command_with_shell,
    validate_command_policy,
};
use soma_core::sandbox::{
    WindowsShellBackend, detect_windows_shell, is_disallowed_windows_bash_path,
    resolve_windows_shell_with_env,
};
use soma_core::{
    BridgeConfig, ConfigureGatewayRequest, CreateSessionRequest, GatewayApiFormat,
    PROGRESSIVE_CORE_TOOLS, SessionBridge, SubmitTurnRequest,
    build_harness_system_prompt_for_shell,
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

#[cfg(target_os = "windows")]
fn host_env_pairs() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

#[cfg(target_os = "windows")]
fn list_own_temp_cmd_scripts() -> Vec<String> {
    let prefix = format!("soma_cmd_{}_", std::process::id());
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(std::env::temp_dir()) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(&prefix)
                && name.ends_with(".cmd")
            {
                found.push(name.to_string());
            }
        }
    }
    found.sort();
    found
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
                            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_w7\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock-model\",\"content\":[],\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}}}}\n\n\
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
// 1. WSL / WindowsApps exclusion & deterministic Git Bash resolution
// ============================================================================

#[test]
fn w7_01_detection_rejects_wsl_and_windowsapps_and_falls_back_cleanly() {
    for bad in [
        r"C:\Windows\System32\bash.exe",
        r"c:\windows\syswow64\bash.exe",
        r"C:\Users\Administrator\AppData\Local\Microsoft\WindowsApps\bash.exe",
        r"\\?\C:\Windows\System32\bash.exe",
    ] {
        assert!(
            is_disallowed_windows_bash_path(Path::new(bad)),
            "must reject disallowed bash stub: {bad}"
        );
    }
    assert!(!is_disallowed_windows_bash_path(Path::new(
        r"C:\Program Files\Git\bin\bash.exe"
    )));
    assert!(!is_disallowed_windows_bash_path(Path::new(
        r"C:\Program Files\Git\usr\bin\bash.exe"
    )));

    // Empty env falls back cleanly to CmdExe even on machines with Git installed.
    let empty_env = make_env_map(&[]);
    assert_eq!(
        resolve_windows_shell_with_env(env_lookup(&empty_env)),
        WindowsShellBackend::CmdExe
    );

    // Explicit WSL / WindowsApps overrides are ignored and fall back to CmdExe.
    let wsl_env = make_env_map(&[
        ("SOMA_WINDOWS_BASH", r"C:\Windows\System32\bash.exe"),
        (
            "CLAUDE_CODE_GIT_BASH_PATH",
            r"C:\Users\Administrator\AppData\Local\Microsoft\WindowsApps\bash.exe",
        ),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env(env_lookup(&wsl_env)),
        WindowsShellBackend::CmdExe
    );

    // Synthetic Git installation tree verifies explicit override, git.exe PATH discovery,
    // usr/bin derivation, and SOMA_WINDOWS_SHELL=cmd override.
    let fake_git_root = tempdir().expect("fake git root");
    let bin_dir = fake_git_root.path().join("bin");
    let usr_bin_dir = fake_git_root.path().join("usr").join("bin");
    let cmd_dir = fake_git_root.path().join("cmd");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::create_dir_all(&usr_bin_dir).expect("mkdir usr/bin");
    fs::create_dir_all(&cmd_dir).expect("mkdir cmd");
    let fake_bash = bin_dir.join("bash.exe");
    let fake_usr_bash = usr_bin_dir.join("bash.exe");
    let fake_git = cmd_dir.join("git.exe");
    fs::write(&fake_bash, b"mock").expect("write bash");
    fs::write(&fake_usr_bash, b"mock").expect("write usr bash");
    fs::write(&fake_git, b"mock").expect("write git");

    // 1) Explicit SOMA_WINDOWS_BASH override (with wrapping quotes).
    let quoted_bash = format!("\"{}\"", fake_usr_bash.display());
    let override_env = make_env_map(&[("SOMA_WINDOWS_BASH", &quoted_bash)]);
    assert_eq!(
        resolve_windows_shell_with_env(env_lookup(&override_env)),
        WindowsShellBackend::GitBash {
            bash_exe: fake_usr_bash.clone(),
            usr_bin: Some(usr_bin_dir.clone()),
        }
    );

    // 2) CLAUDE_CODE_GIT_BASH_PATH fallback.
    let cc_env = make_env_map(&[("CLAUDE_CODE_GIT_BASH_PATH", &fake_bash.to_string_lossy())]);
    assert_eq!(
        resolve_windows_shell_with_env(env_lookup(&cc_env)),
        WindowsShellBackend::GitBash {
            bash_exe: fake_bash.clone(),
            usr_bin: Some(usr_bin_dir.clone()),
        }
    );

    // 3) SOMA_WINDOWS_SHELL=cmd forces CmdExe even when valid override is set.
    let forced_cmd = make_env_map(&[
        ("SOMA_WINDOWS_SHELL", "cmd"),
        ("SOMA_WINDOWS_BASH", &fake_bash.to_string_lossy()),
    ]);
    assert_eq!(
        resolve_windows_shell_with_env(env_lookup(&forced_cmd)),
        WindowsShellBackend::CmdExe
    );

    // 4) git.exe on PATH discovers sibling <git_root>\bin\bash.exe + usr\bin.
    let path_env = make_env_map(&[("PATH", &cmd_dir.to_string_lossy())]);
    assert_eq!(
        resolve_windows_shell_with_env(env_lookup(&path_env)),
        WindowsShellBackend::GitBash {
            bash_exe: fake_bash,
            usr_bin: Some(usr_bin_dir),
        }
    );

    // 5) Live host detection check.
    let detected = detect_windows_shell();
    eprintln!("W7 detected shell backend: {detected:?}");
    #[cfg(target_os = "windows")]
    if let WindowsShellBackend::GitBash {
        ref bash_exe,
        ref usr_bin,
    } = detected
    {
        assert!(!is_disallowed_windows_bash_path(bash_exe));
        assert!(
            bash_exe.is_file(),
            "detected bash does not exist: {bash_exe:?}"
        );
        if let Some(ub) = usr_bin {
            assert!(ub.is_dir(), "derived usr_bin does not exist: {ub:?}");
        }
    }
}

// ============================================================================
// 2. Live Git Bash POSIX capabilities, toolchain parity, env isolation, guards
// ============================================================================

#[cfg(target_os = "windows")]
#[test]
fn w7_02_git_bash_posix_capabilities_env_and_guards() {
    let shell = detect_windows_shell();
    let WindowsShellBackend::GitBash {
        ref bash_exe,
        ref usr_bin,
    } = shell
    else {
        eprintln!("Skipping live Git Bash assertions: no Git Bash detected");
        return;
    };
    eprintln!(
        "W7 live Git Bash proof: bash_exe={}, usr_bin={:?}",
        bash_exe.display(),
        usr_bin
    );

    let base = tempdir().expect("base");
    let space_ws = base.path().join("space dir ws");
    fs::create_dir_all(&space_ws).expect("mkdir space ws");
    let ops = LocalWorkspaceOps::new(space_ws.clone()).expect("ops");
    ops.configure_sandbox(
        SandboxProfile::WorkspaceStandard,
        false,
        ManagedSandboxConfig::disabled(),
    );

    // 1. Single-quoted pipe is never split into a shell pipeline.
    let py_pipe = ops
        .execute_single_approved(
            &make_cmd_call("py-pipe", r#"python -c "print('a|b', 1+1)""#),
            0,
        )
        .expect("py pipe");
    assert!(
        py_pipe.ok && py_pipe.output_preview.contains("a|b 2"),
        "python single-quote pipe failed: {py_pipe:?}"
    );

    let node_check = run_with_shell(
        &space_ws,
        "command -v node",
        SandboxProfile::WorkspaceStandard,
        host_env_pairs(),
        &shell,
    );
    if node_check.status.success() {
        let node_pipe = ops
            .execute_single_approved(
                &make_cmd_call(
                    "node-pipe",
                    r#"node -e "console.log('{{user.nick|anon}}')""#,
                ),
                0,
            )
            .expect("node pipe");
        assert!(
            node_pipe.ok && node_pipe.output_preview.contains("{{user.nick|anon}}"),
            "node single-quote pipe failed: {node_pipe:?}"
        );
    }

    // 2. Multiline heredoc <<'EOF' works natively in one round.
    let hd_out = ops
        .execute_single_approved(
            &make_cmd_call(
                "heredoc",
                "cat <<'EOF' > heredoc_out.txt\nalpha\nbeta|gamma\nEOF\nls && cat heredoc_out.txt && tail -n 1 heredoc_out.txt",
            ),
            0,
        )
        .expect("heredoc");
    assert!(
        hd_out.ok
            && hd_out.output_preview.contains("heredoc_out.txt")
            && hd_out.output_preview.contains("alpha")
            && hd_out.output_preview.contains("beta|gamma"),
        "heredoc + ls/cat/tail failed: {hd_out:?}"
    );

    // 3. Space workspace + non-zero exit code exact passthrough (exit 7).
    let exit_out = ops
        .execute_single_approved(&make_cmd_call("exit-7", "pwd; exit 7"), 0)
        .expect("exit 7");
    assert!(!exit_out.ok, "exit 7 must report ok=false");
    assert!(
        exit_out.output_preview.contains("exit_code=7"),
        "missing exit_code=7: {}",
        exit_out.output_preview
    );
    assert!(
        exit_out.output_preview.contains("space dir ws"),
        "missing space workspace cwd: {}",
        exit_out.output_preview
    );

    // 4. Native python --version and cargo --version under isolated USERPROFILE.
    let isolated_profile = tempdir().expect("isolated profile");
    let mut env_pairs: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            let s = k.to_string_lossy();
            !s.eq_ignore_ascii_case("USERPROFILE")
                && !s.eq_ignore_ascii_case("HOME")
                && !s.eq_ignore_ascii_case("RUSTUP_HOME")
                && !s.eq_ignore_ascii_case("CARGO_HOME")
                && !s.eq_ignore_ascii_case("DEEPSEEK_API_KEY")
                && !s.eq_ignore_ascii_case("OPENAI_API_KEY")
                && !s.eq_ignore_ascii_case("AWS_SECRET_ACCESS_KEY")
        })
        .collect();
    env_pairs.push((
        "USERPROFILE".into(),
        isolated_profile.path().as_os_str().to_os_string(),
    ));
    env_pairs.push((
        "HOME".into(),
        isolated_profile.path().as_os_str().to_os_string(),
    ));
    if let Some(host_home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let host_rustup = PathBuf::from(&host_home).join(".rustup");
        let host_cargo = PathBuf::from(&host_home).join(".cargo");
        if host_rustup.is_dir() && host_cargo.is_dir() {
            env_pairs.push(("RUSTUP_HOME".into(), host_rustup.into_os_string()));
            env_pairs.push(("CARGO_HOME".into(), host_cargo.into_os_string()));
            let cargo_out = run_with_shell(
                &space_ws,
                "cargo --version",
                SandboxProfile::WorkspaceStandard,
                env_pairs.clone(),
                &shell,
            );
            let cargo_stdout = String::from_utf8_lossy(&cargo_out.stdout);
            assert!(
                cargo_out.status.success() && cargo_stdout.contains("cargo "),
                "cargo --version failed under isolated profile: stdout={cargo_stdout} stderr={}",
                String::from_utf8_lossy(&cargo_out.stderr)
            );
        }
    }

    let py_ver = run_with_shell(
        &space_ws,
        "python --version",
        SandboxProfile::WorkspaceStandard,
        env_pairs.clone(),
        &shell,
    );
    assert!(
        py_ver.status.success()
            && (String::from_utf8_lossy(&py_ver.stdout).contains("Python")
                || String::from_utf8_lossy(&py_ver.stderr).contains("Python")),
        "python --version failed: out={} err={}",
        String::from_utf8_lossy(&py_ver.stdout),
        String::from_utf8_lossy(&py_ver.stderr)
    );

    // 5a. Default Git Bash leaves MSYS2 path conversion enabled so native Windows tools resolve
    //     `/tmp/...` arguments without forcing MSYS_NO_PATHCONV=1.
    let tmp_conv = run_with_shell(
        &space_ws,
        "cat > /tmp/soma_w84_test.py <<'EOF'\nprint('tmp_pathconv_ok')\nEOF\npython /tmp/soma_w84_test.py\nrc=$?\nrm -f /tmp/soma_w84_test.py\nexit $rc",
        SandboxProfile::WorkspaceStandard,
        env_pairs.clone(),
        &shell,
    );
    let tmp_stdout = String::from_utf8_lossy(&tmp_conv.stdout);
    assert!(
        tmp_conv.status.success() && tmp_stdout.contains("tmp_pathconv_ok"),
        "expected /tmp path conversion to work with native python: out={tmp_stdout} err={}",
        String::from_utf8_lossy(&tmp_conv.stderr)
    );

    // 5b. MSYS_NO_PATHCONV is NOT force-injected by default, and secrets are stripped.
    env_pairs.push(("DEEPSEEK_API_KEY".into(), "sk-w7-ds-canary".into()));
    env_pairs.push(("OPENAI_API_KEY".into(), "sk-w7-oai-canary".into()));
    env_pairs.push((
        "AWS_SECRET_ACCESS_KEY".into(),
        "aws-w7-secret-canary".into(),
    ));
    let env_default = run_with_shell(
        &space_ws,
        "env",
        SandboxProfile::WorkspaceStandard,
        env_pairs.clone(),
        &shell,
    );
    let env_default_stdout = String::from_utf8_lossy(&env_default.stdout);
    assert!(
        env_default.status.success() && !env_default_stdout.contains("MSYS_NO_PATHCONV=1"),
        "MSYS_NO_PATHCONV=1 must not be force-injected by default: {env_default_stdout}"
    );
    for canary in [
        "DEEPSEEK_API_KEY",
        "sk-w7-ds-canary",
        "OPENAI_API_KEY",
        "sk-w7-oai-canary",
        "AWS_SECRET_ACCESS_KEY",
        "aws-w7-secret-canary",
    ] {
        assert!(
            !env_default_stdout.contains(canary),
            "secret canary leaked into Git Bash env: {canary}"
        );
    }

    // 5c. Explicit caller MSYS_NO_PATHCONV=1 remains allowlisted and passes through.
    env_pairs.push(("MSYS_NO_PATHCONV".into(), "1".into()));
    let env_explicit = run_with_shell(
        &space_ws,
        "env",
        SandboxProfile::WorkspaceStandard,
        env_pairs,
        &shell,
    );
    let env_explicit_stdout = String::from_utf8_lossy(&env_explicit.stdout);
    assert!(
        env_explicit.status.success() && env_explicit_stdout.contains("MSYS_NO_PATHCONV=1"),
        "expected explicit MSYS_NO_PATHCONV=1 to pass through allowlist: {env_explicit_stdout}"
    );

    // 6. Safety guardrails remain enforced before Git Bash spawns.
    let enc_err = validate_command_policy(
        &space_ws,
        "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("encoded powershell must be blocked");
    assert_eq!(enc_err.kind, SandboxViolationKind::PowerShellEncodedCommand);

    let trav_err = validate_command_policy(
        &space_ws,
        "cat ../secret.txt",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("parent traversal must be blocked");
    assert_eq!(trav_err.kind, SandboxViolationKind::PathTraversal);

    let ssh_err = validate_command_policy(
        &space_ws,
        "cat ~/.ssh/id_rsa",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err(".ssh credential access must be blocked");
    assert_eq!(ssh_err.kind, SandboxViolationKind::CredentialStoreAccess);

    let curl_err = validate_command_policy(
        &space_ws,
        "curl https://example.com",
        SandboxProfile::WorkspaceStrict,
    )
    .expect_err("curl must be blocked under WorkspaceStrict");
    assert_eq!(
        curl_err.kind,
        SandboxViolationKind::RestrictedNetworkCommand
    );

    let wrapped_curl_err = validate_command_policy(
        &space_ws,
        "bash --noprofile --norc -c curl https://example.com",
        SandboxProfile::WorkspaceStrict,
    )
    .expect_err("wrapped bash --noprofile --norc -c curl must be blocked");
    assert_eq!(
        wrapped_curl_err.kind,
        SandboxViolationKind::RestrictedNetworkCommand
    );
}

// ============================================================================
// 3. CmdExe fallback channel remains intact (W5 quotes, W6 multiline, guards)
// ============================================================================

#[cfg(target_os = "windows")]
#[test]
fn w7_03_cmd_exe_fallback_preserves_w5_w6_behavior_and_guards() {
    let ws = tempdir().expect("ws");
    let cmd_shell = WindowsShellBackend::CmdExe;

    // 1. W5 single-line python double quotes preserved under CmdExe.
    let py_out = run_with_shell(
        ws.path(),
        r#"python -c "import sys; print('ok', 1 + 1)""#,
        SandboxProfile::WorkspaceStandard,
        host_env_pairs(),
        &cmd_shell,
    );
    assert!(
        py_out.status.success() && String::from_utf8_lossy(&py_out.stdout).contains("ok 2"),
        "CmdExe python quote test failed: out={} err={}",
        String::from_utf8_lossy(&py_out.stdout),
        String::from_utf8_lossy(&py_out.stderr)
    );

    // 2. W6 multiline command runs via temp .cmd and RAII guard deletes it.
    let before = list_own_temp_cmd_scripts();
    let (mut prepared, _report) = prepare_sandboxed_command_with_shell(
        ws.path(),
        "echo first\necho second",
        SandboxProfile::WorkspaceStandard,
        &cmd_shell,
    )
    .expect("prepare cmd multiline");
    let guard = prepared.cleanup_guard.take();
    assert!(
        guard.is_some(),
        "CmdExe multiline must attach TempCommandScriptGuard"
    );
    let seq_out = prepared.command.output().expect("run cmd multiline");
    drop(guard);
    let after = list_own_temp_cmd_scripts();
    let seq_stdout = String::from_utf8_lossy(&seq_out.stdout);
    assert!(
        seq_out.status.success() && seq_stdout.contains("first") && seq_stdout.contains("second"),
        "CmdExe multiline failed: out={seq_stdout} err={}",
        String::from_utf8_lossy(&seq_out.stderr)
    );
    assert_eq!(before, after, "temporary .cmd script leaked");

    // 3. Guards still block dangerous commands under CmdExe.
    assert!(
        prepare_sandboxed_command_with_shell(
            ws.path(),
            "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
            SandboxProfile::WorkspaceStandard,
            &cmd_shell,
        )
        .is_err()
    );
    assert!(
        prepare_sandboxed_command_with_shell(
            ws.path(),
            r"type ..\secret.txt",
            SandboxProfile::WorkspaceStandard,
            &cmd_shell,
        )
        .is_err()
    );
}

// ============================================================================
// 4. Dynamic shell system prompt, KV prefix stability & <= 3,550 B schema cap
// ============================================================================

#[tokio::test]
async fn w7_04_dynamic_shell_prompt_kv_stability_and_schema_budget() {
    let ws = tempdir().expect("ws");

    let bash_backend = WindowsShellBackend::GitBash {
        bash_exe: PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
        usr_bin: Some(PathBuf::from(r"C:\Program Files\Git\usr\bin")),
    };
    let bash_prompt = build_harness_system_prompt_for_shell(ws.path(), Some(&bash_backend));
    assert!(bash_prompt.contains("bash (Git Bash on Windows)"));
    assert!(bash_prompt.contains("<<'EOF'"));
    assert!(bash_prompt.contains("one-shot inline commands"));

    let cmd_prompt =
        build_harness_system_prompt_for_shell(ws.path(), Some(&WindowsShellBackend::CmdExe));
    assert!(cmd_prompt.contains("cmd.exe (/D /S /C)"));
    assert!(cmd_prompt.contains("one-shot inline commands"));

    // Multi-round OpenAI wire check: prompt & tools[] byte-stable across rounds.
    let (oai_url, oai_cap, oai_srv) = spawn_mock_openai(vec![
        tool_call_sse("c1", "list_files", &json!({ "max_entries": 2 })),
        stop_sse("done"),
    ])
    .await;
    let data_dir = tempdir().expect("data");
    let bridge = open_bridge(data_dir.path(), ws.path(), &oai_url);
    create_sess(&bridge, "w7-oai");
    bridge
        .set_permission_mode("w7-oai", PermissionMode::AutoEdit)
        .expect("auto_edit");
    let _ = bridge
        .submit_turn(
            "w7-oai",
            SubmitTurnRequest {
                content: "inspect".to_string(),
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
        .expect("oai turn");
    let (oai_tools_bytes, oai_sys_bytes) = {
        let reqs = oai_cap.lock();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].1["tools"], reqs[1].1["tools"]);
        assert_eq!(reqs[0].1["messages"][0], reqs[1].1["messages"][0]);
        let tools = reqs[0].1["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), PROGRESSIVE_CORE_TOOLS.len());
        (
            serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len(),
            reqs[0].1["messages"][0]["content"]
                .as_str()
                .unwrap_or("")
                .len(),
        )
    };
    oai_srv.abort();

    // Anthropic wire check: core 11 tool schemas <= 3,550 B.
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
    create_sess(&bridge, "w7-anth");
    let _ = bridge
        .submit_turn(
            "w7-anth",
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
        let tools = reqs[0].1["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), PROGRESSIVE_CORE_TOOLS.len());
        serde_json::to_vec(&reqs[0].1["tools"]).expect("ser").len()
    };
    anth_srv.abort();

    eprintln!(
        "W7 budget proof: openai_tools={oai_tools_bytes} B, anthropic_tools={anth_tools_bytes} B, oai_sys={oai_sys_bytes} B"
    );
    assert!(
        oai_tools_bytes <= 3_800,
        "OpenAI core tools schema exceeded 3,800 B: {oai_tools_bytes} B"
    );
    assert!(
        anth_tools_bytes <= 3_550,
        "Anthropic core tools schema exceeded 3,550 B: {anth_tools_bytes} B"
    );
}
