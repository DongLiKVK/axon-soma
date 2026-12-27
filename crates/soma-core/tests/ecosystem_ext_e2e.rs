use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use http::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::mcp_http::{McpHttpClient, McpHttpConfig, McpHttpRetryPolicy};
use soma_core::skills_discovery::{
    SkillDiagnosticSeverity, SkillIndexEntry, SkillLintLimits, lint_skills_directory,
    lint_skills_directory_with_limits, lint_workspace_skills, read_skill_body,
    validate_skill_package, validate_skill_package_with_limits,
};
use soma_core::{
    ExtensionHookV1, ExtensionManifestV1, ExtensionMcpServerV1, ExtensionSkillV1, HookDecision,
    HookErrorKind, HookEventV1, HookExecutionLimits, HookOutcomeKind, McpCallError,
    McpRestartPolicy, McpRuntime, execute_extension_hooks, lint_extension_manifest_v1_with_limits,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use uuid::Uuid;

type BoxRespFuture = Pin<Box<dyn Future<Output = Response<Full<Bytes>>> + Send>>;

async fn spawn_mock_http_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(Request<Incoming>) -> BoxRespFuture + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    let handler = Arc::new(handler);

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req| {
                    let fut = h(req);
                    async move { Ok::<_, Infallible>(fut.await) }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    (format!("http://{addr}/mcp"), task)
}

async fn read_req_json(req: Request<Incoming>) -> (http::HeaderMap, Value) {
    let headers = req.headers().clone();
    let bytes = req
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let json_val: Value = serde_json::from_slice(&bytes).expect("parse json");
    (headers, json_val)
}

fn write_py_script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, body).expect("write python script");
    path.to_string_lossy().to_string()
}

fn make_skill_package(root: &Path, folder: &str, content: &str) -> std::path::PathBuf {
    let pkg = root.join(folder);
    fs::create_dir_all(&pkg).expect("create skill dir");
    fs::write(pkg.join("SKILL.md"), content).expect("write SKILL.md");
    pkg
}

fn json_rpc_ok(id: Value, result: Value, session_id: Option<&str>) -> Response<Full<Bytes>> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json");
    if let Some(sid) = session_id {
        builder = builder.header("mcp-session-id", sid);
    }
    builder
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("build response")
}

// ---------------------------------------------------------------------------
// 1-6: Skills & Extension Package Static Validator + Prompt Volume Gates
// ---------------------------------------------------------------------------

#[test]
fn skill_validator_accepts_valid_package_and_measures_bytes() {
    let tmp = tempdir().expect("tempdir");
    let body_text = "Always run targeted unit tests before finishing.\n";
    let pkg = make_skill_package(
        tmp.path(),
        "rust-testing",
        &format!(
            "---\nname: rust-testing\ndescription: Focused Rust testing guidance\n---\n\n{body_text}"
        ),
    );

    let report = validate_skill_package(&pkg);
    assert!(report.valid, "diagnostics: {:?}", report.diagnostics);
    assert!(!report.has_errors());
    assert!(!report.has_warnings());
    assert_eq!(report.skill_name.as_deref(), Some("rust-testing"));
    assert_eq!(report.body_bytes, body_text.len());
    assert_eq!(
        report.description_bytes,
        "Focused Rust testing guidance".len()
    );
}

#[test]
fn skill_validator_rejects_missing_frontmatter_and_required_fields() {
    let tmp = tempdir().expect("tempdir");

    // Missing SKILL.md entirely
    let empty_dir = tmp.path().join("empty-pkg");
    fs::create_dir_all(&empty_dir).expect("mkdir");
    let r_missing = validate_skill_package(&empty_dir);
    assert!(!r_missing.valid);
    assert!(
        r_missing
            .diagnostics
            .iter()
            .any(|d| d.code == "missing_skill_file" && d.severity == SkillDiagnosticSeverity::Error)
    );

    // Missing frontmatter fence
    let no_fm = make_skill_package(tmp.path(), "no-fm", "# Just markdown\nNo YAML header.");
    let r_no_fm = validate_skill_package(&no_fm);
    assert!(!r_no_fm.valid);
    assert!(
        r_no_fm
            .diagnostics
            .iter()
            .any(|d| d.code == "missing_frontmatter")
    );

    // Missing name and description
    let blank_fm = make_skill_package(tmp.path(), "blank-fm", "---\ntags: [a]\n---\n\nBody text");
    let r_blank = validate_skill_package(&blank_fm);
    assert!(!r_blank.valid);
    assert!(
        r_blank
            .diagnostics
            .iter()
            .any(|d| d.code == "missing_frontmatter_name")
    );
    assert!(
        r_blank
            .diagnostics
            .iter()
            .any(|d| d.code == "missing_frontmatter_description")
    );
}

#[test]
fn skill_validator_detects_duplicate_names_across_directory() {
    let tmp = tempdir().expect("tempdir");
    let skills_root = tmp.path().join("skills");
    make_skill_package(
        &skills_root,
        "alpha",
        "---\nname: shared-skill\ndescription: First definition\n---\n\nFirst body",
    );
    make_skill_package(
        &skills_root,
        "beta",
        "---\nname: shared-skill\ndescription: Second definition\n---\n\nSecond body",
    );

    let report = lint_skills_directory(&skills_root);
    assert!(!report.valid);
    assert_eq!(report.packages_checked, 2);
    assert!(report.error_count() >= 1);
    let dup = report
        .diagnostics
        .iter()
        .find(|d| d.code == "duplicate_skill_name")
        .expect("duplicate_skill_name diagnostic");
    assert_eq!(dup.skill_name.as_deref(), Some("shared-skill"));
    assert!(dup.message.contains("alpha") && dup.message.contains("beta"));

    // Also test cross-directory collision via lint_workspace_skills
    let ws = tempdir().expect("ws");
    let global = tempdir().expect("global");
    make_skill_package(
        &global.path().join("skills"),
        "g-dup",
        "---\nname: deploy\ndescription: Global deploy\n---\n\nGlobal",
    );
    make_skill_package(
        &ws.path().join(".soma").join("skills"),
        "w-dup",
        "---\nname: deploy\ndescription: Workspace deploy\n---\n\nWorkspace",
    );
    let ws_report =
        lint_workspace_skills(ws.path(), Some(global.path()), &SkillLintLimits::default());
    assert!(!ws_report.valid);
    assert!(
        ws_report
            .diagnostics
            .iter()
            .any(|d| d.code == "duplicate_skill_name" && d.skill_name.as_deref() == Some("deploy"))
    );
}

#[test]
fn skill_validator_rejects_path_traversal_and_escape_names() {
    let tmp = tempdir().expect("tempdir");

    // Parent traversal in package_dir path
    let traversal_path = tmp.path().join("a").join("..").join("b");
    let r_path = validate_skill_package(&traversal_path);
    assert!(!r_path.valid);
    assert!(
        r_path
            .diagnostics
            .iter()
            .any(|d| d.code == "path_traversal")
    );

    // Traversal tokens in frontmatter name
    for bad_name in ["../escape", "nested/skill", "win\\escape"] {
        let dir_name = bad_name.replace(['/', '\\', '.'], "_");
        let pkg = make_skill_package(
            tmp.path(),
            &format!("bad-{dir_name}"),
            &format!("---\nname: {bad_name}\ndescription: malicious\n---\n\nbody"),
        );
        let rep = validate_skill_package(&pkg);
        assert!(!rep.valid, "expected invalid for name '{bad_name}'");
        assert!(
            rep.diagnostics.iter().any(|d| d.code == "path_traversal"),
            "expected path_traversal for name '{bad_name}', got {:?}",
            rep.diagnostics
        );
    }

    // read_skill_body path escape defense
    let safe_base = tmp.path().join("safe-skill");
    fs::create_dir_all(&safe_base).expect("mkdir");
    let secret_file = tmp.path().join("secret.md");
    fs::write(&secret_file, "SECRET").expect("write secret");
    let evil_entry = SkillIndexEntry {
        name: "evil".to_string(),
        description: "escape".to_string(),
        scope: "workspace".to_string(),
        path: safe_base.join("..").join("secret.md"),
        base_dir: safe_base,
    };
    let err = read_skill_body(&[evil_entry], "evil", 1024).expect_err("must reject traversal");
    assert!(err.to_string().contains("escapes base_dir"));

    // Opportunistic symlink escape check (skipped if OS denies unprivileged symlink creation)
    let outside = tmp.path().join("outside.md");
    fs::write(
        &outside,
        "---\nname: sym\ndescription: outside\n---\n\nleak",
    )
    .expect("write");
    let sym_pkg = tmp.path().join("sym-pkg");
    fs::create_dir_all(&sym_pkg).expect("mkdir");
    #[cfg(unix)]
    let sym_res = std::os::unix::fs::symlink(&outside, sym_pkg.join("SKILL.md"));
    #[cfg(windows)]
    let sym_res = std::os::windows::fs::symlink_file(&outside, sym_pkg.join("SKILL.md"));
    if sym_res.is_ok() {
        let rep = validate_skill_package(&sym_pkg);
        assert!(!rep.valid);
        assert!(rep.diagnostics.iter().any(|d| d.code == "path_traversal"));
    }
}

#[test]
fn skill_validator_enforces_prompt_volume_warn_and_error_gates() {
    let tmp = tempdir().expect("tempdir");
    let limits = SkillLintLimits {
        max_body_warn_bytes: 100,
        max_body_error_bytes: 250,
        max_description_warn_bytes: 40,
        max_total_warn_bytes: 180,
    };

    let root = tmp.path().join("skills");
    let warn_pkg = make_skill_package(
        &root,
        "warn-pkg",
        &format!(
            "---\nname: warn-skill\ndescription: {}\n---\n\n{}",
            "d".repeat(55),
            "x".repeat(140)
        ),
    );
    let warn_rep = validate_skill_package_with_limits(&warn_pkg, &limits);
    assert!(warn_rep.valid, "warning alone should keep package valid");
    assert!(warn_rep.has_warnings());
    assert!(
        warn_rep
            .diagnostics
            .iter()
            .any(|d| d.code == "prompt_description_oversize" && d.byte_count == Some(55))
    );
    assert!(
        warn_rep
            .diagnostics
            .iter()
            .any(|d| d.code == "prompt_body_oversize_warn" && d.byte_count == Some(140))
    );

    let err_pkg = make_skill_package(
        &root,
        "err-pkg",
        &format!(
            "---\nname: err-skill\ndescription: Too large\n---\n\n{}",
            "y".repeat(300)
        ),
    );
    let err_rep = validate_skill_package_with_limits(&err_pkg, &limits);
    assert!(!err_rep.valid, "oversize error must mark package invalid");
    assert!(
        err_rep
            .diagnostics
            .iter()
            .any(|d| d.code == "prompt_body_oversize_error" && d.byte_count == Some(300))
    );

    let dir_rep = lint_skills_directory_with_limits(&root, &limits);
    assert!(!dir_rep.valid);
    assert!(
        dir_rep
            .diagnostics
            .iter()
            .any(|d| d.code == "total_prompt_budget_exceeded")
    );
}

#[test]
fn extension_manifest_linter_flags_duplicate_skills_traversal_and_prompt_bloat() {
    let manifest = ExtensionManifestV1 {
        manifest_version: 1,
        id: "bloated-ext".to_string(),
        name: "Bloated Ext".to_string(),
        version: "1.0.0".to_string(),
        description: "Test linter".to_string(),
        required_capabilities: vec!["skills.v1".to_string()],
        skills: vec![
            ExtensionSkillV1 {
                id: "dup".to_string(),
                title: "First".to_string(),
                prompt_fragment: "a".repeat(120),
                trigger_hint: None,
            },
            ExtensionSkillV1 {
                id: "dup".to_string(),
                title: "Second".to_string(),
                prompt_fragment: "b".repeat(260),
                trigger_hint: None,
            },
            ExtensionSkillV1 {
                id: "../evil".to_string(),
                title: "Evil".to_string(),
                prompt_fragment: "ok".to_string(),
                trigger_hint: None,
            },
        ],
        mcp_servers: Vec::new(),
        http_mcp_servers: Vec::new(),
        hooks: Vec::new(),
        policy_hints: None,
        theme_tokens: BTreeMap::new(),
        ui_slots: Vec::new(),
    };

    let limits = SkillLintLimits {
        max_body_warn_bytes: 100,
        max_body_error_bytes: 200,
        max_description_warn_bytes: 64,
        max_total_warn_bytes: 300,
    };
    let diags = lint_extension_manifest_v1_with_limits(&manifest, &limits);
    let codes: Vec<&str> = diags.iter().map(|d| d.code.as_str()).collect();
    assert!(codes.contains(&"invalid_manifest"), "codes: {codes:?}");
    assert!(codes.contains(&"duplicate_skill_name"), "codes: {codes:?}");
    assert!(codes.contains(&"path_traversal"), "codes: {codes:?}");
    assert!(
        codes.contains(&"prompt_body_oversize_warn"),
        "codes: {codes:?}"
    );
    assert!(
        codes.contains(&"prompt_body_oversize_error"),
        "codes: {codes:?}"
    );
    assert!(
        codes.contains(&"total_prompt_budget_exceeded"),
        "codes: {codes:?}"
    );
}

// ---------------------------------------------------------------------------
// 7-12: Remote HTTP MCP Resilience
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_http_rehandshakes_automatically_on_404_expired_session() {
    let init_count = Arc::new(AtomicUsize::new(0));
    let call_count = Arc::new(AtomicUsize::new(0));
    let seen_sids = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));

    let ic = Arc::clone(&init_count);
    let cc = Arc::clone(&call_count);
    let ss = Arc::clone(&seen_sids);

    let (url, task) = spawn_mock_http_server(move |req| {
        let ic = Arc::clone(&ic);
        let cc = Arc::clone(&cc);
        let ss = Arc::clone(&ss);
        Box::pin(async move {
            let (headers, body) = read_req_json(req).await;
            let sid = headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let method = body["method"].as_str().unwrap_or("").to_string();
            let id = body.get("id").cloned().unwrap_or(json!(1));
            ss.lock().push((method.clone(), sid.clone()));

            match method.as_str() {
                "initialize" => {
                    let n = ic.fetch_add(1, Ordering::SeqCst) + 1;
                    let new_sid = format!("sess-{n}");
                    json_rpc_ok(
                        id,
                        json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} }
                        }),
                        Some(&new_sid),
                    )
                }
                "tools/call" => {
                    let n = cc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 && sid.as_deref() == Some("sess-1") {
                        return Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .header(CONTENT_TYPE, "text/plain")
                            .body(Full::new(Bytes::from("session expired")))
                            .expect("404 resp");
                    }
                    assert_eq!(sid.as_deref(), Some("sess-2"));
                    json_rpc_ok(
                        id,
                        json!({ "content": [{ "type": "text", "text": "recovered-after-404" }] }),
                        None,
                    )
                }
                other => panic!("unexpected method: {other}"),
            }
        })
    })
    .await;

    let client = McpHttpClient::new_with_env_lookup(
        McpHttpConfig {
            name: "http-404".to_string(),
            url,
            auth_env: None,
            timeout_ms: Some(5_000),
            read_only_hint: true,
        },
        |_| None,
    )
    .expect("client");

    client.initialize().await.expect("initial init");
    assert_eq!(client.session_id().as_deref(), Some("sess-1"));

    let out = client
        .call_tool("ping", json!({}))
        .await
        .expect("call after 404 rehandshake");
    assert!(out.ok);
    assert_eq!(out.output_text, "recovered-after-404");
    assert_eq!(client.session_id().as_deref(), Some("sess-2"));
    assert_eq!(client.stats().session_rehandshakes, 1);

    task.abort();
}

#[tokio::test]
async fn mcp_http_rehandshakes_automatically_on_410_gone_session_and_bounds_loop() {
    let init_count = Arc::new(AtomicUsize::new(0));
    let ic = Arc::clone(&init_count);

    let (url, task) = spawn_mock_http_server(move |req| {
        let ic = Arc::clone(&ic);
        Box::pin(async move {
            let (_headers, body) = read_req_json(req).await;
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(json!(1));
            if method == "initialize" {
                let n = ic.fetch_add(1, Ordering::SeqCst) + 1;
                json_rpc_ok(
                    id,
                    json!({ "protocolVersion": "2025-03-26", "capabilities": {} }),
                    Some(&format!("sess-gone-{n}")),
                )
            } else {
                // Always return 410 Gone to verify client only re-handshakes once.
                Response::builder()
                    .status(StatusCode::GONE)
                    .header(CONTENT_TYPE, "text/plain")
                    .body(Full::new(Bytes::from("session permanently gone")))
                    .expect("410 resp")
            }
        })
    })
    .await;

    let client = McpHttpClient::new_with_env_lookup(
        McpHttpConfig {
            name: "http-410".to_string(),
            url,
            auth_env: None,
            timeout_ms: Some(5_000),
            read_only_hint: true,
        },
        |_| None,
    )
    .expect("client");

    client.initialize().await.expect("initial init");
    let err = client
        .call_tool("ping", json!({}))
        .await
        .expect_err("persistent 410 must fail after single rehandshake");
    assert!(matches!(err, McpCallError::Degraded { .. }));
    assert_eq!(init_count.load(Ordering::SeqCst), 2);
    assert_eq!(client.stats().session_rehandshakes, 1);

    task.abort();
}

#[tokio::test]
async fn mcp_http_retries_429_502_503_with_finite_exponential_backoff() {
    let attempt = Arc::new(AtomicUsize::new(0));
    let ac = Arc::clone(&attempt);

    let (url, task) = spawn_mock_http_server(move |req| {
        let ac = Arc::clone(&ac);
        Box::pin(async move {
            let (_headers, body) = read_req_json(req).await;
            let id = body.get("id").cloned().unwrap_or(json!(1));
            let n = ac.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(RETRY_AFTER, "0")
                    .body(Full::new(Bytes::from("rate limited")))
                    .expect("429"),
                1 => Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Full::new(Bytes::from("bad gateway")))
                    .expect("502"),
                2 => Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(Full::new(Bytes::from("unavailable")))
                    .expect("503"),
                _ => json_rpc_ok(
                    id,
                    json!({ "content": [{ "type": "text", "text": "ok-on-attempt-4" }] }),
                    None,
                ),
            }
        })
    })
    .await;

    let client = McpHttpClient::new_with_env_lookup(
        McpHttpConfig {
            name: "http-retry".to_string(),
            url,
            auth_env: None,
            timeout_ms: Some(5_000),
            read_only_hint: true,
        },
        |_| None,
    )
    .expect("client")
    .with_retry_policy(McpHttpRetryPolicy {
        max_retries: 3,
        initial_backoff_ms: 15,
        max_backoff_ms: 100,
    });

    let started = Instant::now();
    let out = client
        .call_tool("flaky", json!({}))
        .await
        .expect("should succeed on 4th attempt");
    assert!(out.ok);
    assert_eq!(out.output_text, "ok-on-attempt-4");
    assert_eq!(attempt.load(Ordering::SeqCst), 4);
    assert_eq!(client.stats().retry_count, 3);
    assert!(started.elapsed() >= Duration::from_millis(40));

    task.abort();
}

#[tokio::test]
async fn mcp_http_does_not_retry_non_retryable_4xx_errors() {
    let attempt = Arc::new(AtomicUsize::new(0));
    let ac = Arc::clone(&attempt);

    let (url, task) = spawn_mock_http_server(move |req| {
        let ac = Arc::clone(&ac);
        Box::pin(async move {
            let _ = read_req_json(req).await;
            ac.fetch_add(1, Ordering::SeqCst);
            Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header(CONTENT_TYPE, "text/plain")
                .body(Full::new(Bytes::from("forbidden")))
                .expect("403")
        })
    })
    .await;

    let client = McpHttpClient::new_with_env_lookup(
        McpHttpConfig {
            name: "http-403".to_string(),
            url,
            auth_env: None,
            timeout_ms: Some(5_000),
            read_only_hint: true,
        },
        |_| None,
    )
    .expect("client")
    .with_retry_policy(McpHttpRetryPolicy {
        max_retries: 3,
        initial_backoff_ms: 10,
        max_backoff_ms: 50,
    });

    let err = client
        .call_tool("secret", json!({}))
        .await
        .expect_err("403 must not retry");
    assert!(matches!(err, McpCallError::Degraded { .. }));
    assert_eq!(attempt.load(Ordering::SeqCst), 1);
    assert_eq!(client.stats().retry_count, 0);

    task.abort();
}

#[tokio::test]
async fn mcp_http_enforces_sse_frame_size_hard_cap() {
    let (url, task) = spawn_mock_http_server(move |req| {
        Box::pin(async move {
            let (_headers, body) = read_req_json(req).await;
            let id = body.get("id").cloned().unwrap_or(json!(1));
            let oversized = "Z".repeat(4096);
            let sse = format!(
                "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{oversized}\"}}]}}}} \n\n"
            );
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .body(Full::new(Bytes::from(sse)))
                .expect("sse resp")
        })
    })
    .await;

    let client = McpHttpClient::new_with_env_lookup(
        McpHttpConfig {
            name: "http-sse-cap".to_string(),
            url,
            auth_env: None,
            timeout_ms: Some(5_000),
            read_only_hint: true,
        },
        |_| None,
    )
    .expect("client")
    .with_max_sse_frame_bytes(512);

    let err = client
        .call_tool("big_stream", json!({}))
        .await
        .expect_err("oversized SSE frame must fail");
    match err {
        McpCallError::Degraded { diagnostic, .. } => {
            assert!(
                diagnostic.contains("512") || diagnostic.contains("frame"),
                "unexpected diagnostic: {diagnostic}"
            );
        }
        other => panic!("unexpected error variant: {other:?}"),
    }

    task.abort();
}

#[tokio::test]
async fn mcp_http_redacts_auth_headers_in_debug_logs_and_errors() {
    let raw_secret = "tok_live_987654321_xyz";
    let (url, task) = spawn_mock_http_server(move |req| {
        Box::pin(async move {
            let auth = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = format!(
                "Authorization: {auth}\nX-API-Key: supersecret-key-val\nBasic dXNlcjpwYXNzMTIz"
            );
            Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(CONTENT_TYPE, "text/plain")
                .body(Full::new(Bytes::from(body)))
                .expect("401")
        })
    })
    .await;

    let client = McpHttpClient::new_with_env_lookup(
        McpHttpConfig {
            name: "http-redact".to_string(),
            url,
            auth_env: Some("MY_MCP_TOKEN".to_string()),
            timeout_ms: Some(5_000),
            read_only_hint: true,
        },
        move |k| (k == "MY_MCP_TOKEN").then(|| raw_secret.to_string()),
    )
    .expect("client");

    let dbg = format!("{client:?}");
    assert!(!dbg.contains(raw_secret));
    assert!(dbg.contains("[REDACTED]"));

    let redacted_hdrs = client.redacted_request_headers();
    let auth_entry = redacted_hdrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .expect("auth header entry");
    assert_eq!(auth_entry.1, "[REDACTED]");

    let err_text = client
        .initialize()
        .await
        .expect_err("expected 401")
        .to_string();
    assert!(!err_text.contains(raw_secret), "leaked secret: {err_text}");
    assert!(
        !err_text.contains("supersecret-key-val"),
        "leaked x-api-key: {err_text}"
    );
    assert!(
        !err_text.contains("dXNlcjpwYXNzMTIz"),
        "leaked basic auth: {err_text}"
    );

    task.abort();
}

// ---------------------------------------------------------------------------
// 13-16: Stdio MCP Resilience
// ---------------------------------------------------------------------------

#[test]
fn mcp_stdio_init_timeout_kills_process_and_reports_diagnostic() {
    let tmp = tempdir().expect("tempdir");
    let script = write_py_script(tmp.path(), "hang_init.py", "import time\ntime.sleep(30)\n");
    let runtime = McpRuntime::new();
    let started = Instant::now();
    let err = runtime
        .start_extension(
            "ext-init-to",
            Uuid::new_v4(),
            tmp.path(),
            vec![ExtensionMcpServerV1 {
                name: "srv".to_string(),
                command: "python".to_string(),
                args: vec!["-u".to_string(), script],
                env_keys: Vec::new(),
                read_only_hint: true,
                timeout_ms: Some(250),
            }],
            Vec::new(),
        )
        .expect_err("init must time out");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(err.contains("initialization timed out"), "err: {err}");
    assert!(runtime.extension_pids("ext-init-to").is_empty());
}

#[test]
fn mcp_stdio_protocol_version_negotiation_failure_diagnostic() {
    let tmp = tempdir().expect("tempdir");
    let script = write_py_script(
        tmp.path(),
        "bad_ver.py",
        r#"import sys, json
for line in sys.stdin:
    req = json.loads(line)
    if req.get("method") == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"1999-01-01","capabilities":{}}}) + "\n")
        sys.stdout.flush()
"#,
    );
    let runtime = McpRuntime::new();
    let err = runtime
        .start_extension(
            "ext-bad-ver",
            Uuid::new_v4(),
            tmp.path(),
            vec![ExtensionMcpServerV1 {
                name: "srv".to_string(),
                command: "python".to_string(),
                args: vec!["-u".to_string(), script],
                env_keys: Vec::new(),
                read_only_hint: true,
                timeout_ms: Some(3_000),
            }],
            Vec::new(),
        )
        .expect_err("unsupported protocol version must fail");
    assert!(
        err.contains("protocol version negotiation failed") && err.contains("1999-01-01"),
        "err: {err}"
    );
    assert!(runtime.extension_pids("ext-bad-ver").is_empty());
}

#[test]
fn mcp_stdio_crash_restart_backoff_counter_and_circuit_breaker() {
    let tmp = tempdir().expect("tempdir");
    let script = write_py_script(
        tmp.path(),
        "crash_fast.py",
        "import sys\nsys.stderr.write('boom on boot\\n')\nsys.exit(3)\n",
    );
    let runtime = McpRuntime::with_restart_policy(McpRestartPolicy {
        max_restarts: 2,
        base_backoff_ms: 80,
        max_backoff_ms: 500,
        reset_window_ms: 10_000,
    });

    let err1 = runtime
        .start_extension(
            "ext-crash",
            Uuid::new_v4(),
            tmp.path(),
            vec![ExtensionMcpServerV1 {
                name: "srv".to_string(),
                command: "python".to_string(),
                args: vec!["-u".to_string(), script],
                env_keys: Vec::new(),
                read_only_hint: true,
                timeout_ms: Some(2_000),
            }],
            Vec::new(),
        )
        .expect_err("first start fails");
    assert!(!err1.is_empty());

    let st1 = runtime
        .restart_status("ext-crash")
        .expect("restart status recorded");
    assert_eq!(st1.crash_count, 1);
    assert_eq!(st1.backoff_ms, 80);
    assert!(!st1.exhausted);

    // Immediate retry must be blocked by backoff window.
    let backoff_err = runtime
        .try_restart_extension("ext-crash")
        .expect_err("backoff must block immediate restart");
    assert!(backoff_err.contains("backoff"), "err: {backoff_err}");

    // Wait for backoff window to elapse, then retry -> hits max_restarts=2 circuit breaker.
    std::thread::sleep(Duration::from_millis(100));
    let _err2 = runtime
        .try_restart_extension("ext-crash")
        .expect_err("second start also fails");
    let st2 = runtime.restart_status("ext-crash").expect("status 2");
    assert_eq!(st2.crash_count, 2);
    assert_eq!(st2.backoff_ms, 160);
    assert!(st2.exhausted);

    // Circuit breaker remains open even after waiting past backoff.
    std::thread::sleep(Duration::from_millis(180));
    let open_err = runtime
        .try_restart_extension("ext-crash")
        .expect_err("circuit breaker must stay open");
    assert!(open_err.contains("circuit breaker open"), "err: {open_err}");
}

#[test]
fn mcp_stdio_reaps_unexpectedly_exited_zombie_process() {
    let tmp = tempdir().expect("tempdir");
    let script = write_py_script(
        tmp.path(),
        "die_later.py",
        r#"import sys, json, time
for line in sys.stdin:
    req = json.loads(line)
    m = req.get("method")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}) + "\n")
        sys.stdout.flush()
    elif m == "tools/list":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":{"tools":[{"name":"ping","description":"ping","inputSchema":{"type":"object"}}]}}) + "\n")
        sys.stdout.flush()
        time.sleep(0.15)
        sys.exit(7)
"#,
    );
    let runtime = McpRuntime::new();
    runtime
        .start_extension(
            "ext-zombie",
            Uuid::new_v4(),
            tmp.path(),
            vec![ExtensionMcpServerV1 {
                name: "srv".to_string(),
                command: "python".to_string(),
                args: vec!["-u".to_string(), script],
                env_keys: Vec::new(),
                read_only_hint: true,
                timeout_ms: Some(3_000),
            }],
            Vec::new(),
        )
        .expect("start succeeds before delayed exit");

    assert_eq!(runtime.extension_pids("ext-zombie").len(), 1);
    std::thread::sleep(Duration::from_millis(350));

    let reaped = runtime.reap_dead_processes();
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].0, "ext-zombie");
    assert_eq!(reaped[0].1, "srv");
    assert!(runtime.extension_pids("ext-zombie").is_empty());

    let st = runtime
        .restart_status("ext-zombie")
        .expect("crash recorded on reap");
    assert_eq!(st.crash_count, 1);
}

// ---------------------------------------------------------------------------
// 17-20: Hooks v1 Deterministic Execution & Isolation Boundary
// ---------------------------------------------------------------------------

#[test]
fn hooks_v1_distinguishes_policy_block_exit2_and_json_deny_from_runtime_error() {
    let tmp = tempdir().expect("tempdir");
    let py_exit2 = write_py_script(
        tmp.path(),
        "exit2.py",
        "import sys, json\nsys.stdout.write(json.dumps({'reason':'policy forbids write'}))\nsys.exit(2)\n",
    );
    let py_json_deny = write_py_script(
        tmp.path(),
        "json_deny.py",
        "import sys, json\nsys.stdout.write(json.dumps({'decision':'deny','reason':'blocked by rule'}))\n",
    );
    let py_crash = write_py_script(
        tmp.path(),
        "crash1.py",
        "import sys\nsys.stderr.write('unexpected boom')\nsys.exit(1)\n",
    );

    let limits = HookExecutionLimits::default();

    // Exit 2 -> PolicyBlock (ok=true, NOT degraded)
    let r2 = execute_extension_hooks(
        &[(
            "ext-pol".to_string(),
            ExtensionHookV1 {
                event: HookEventV1::PreToolUse,
                tool_pattern: None,
                command: "python".to_string(),
                args: vec!["-u".to_string(), py_exit2],
                env_keys: Vec::new(),
                timeout_ms: Some(2_000),
                fail_closed: false,
            },
        )],
        HookEventV1::PreToolUse,
        tmp.path(),
        Some("write_file"),
        &json!({}),
        &limits,
    );
    assert_eq!(r2.decision_kind, HookOutcomeKind::PolicyBlock);
    assert!(
        matches!(r2.decision, HookDecision::Deny { ref reason } if reason.contains("policy forbids write"))
    );
    assert!(r2.has_policy_block());
    assert!(!r2.has_runtime_error());
    assert!(r2.degraded_extensions.is_empty());
    assert!(r2.outcomes[0].ok);

    // JSON {"decision":"deny"} -> PolicyBlock (ok=true, NOT degraded)
    let r_json = execute_extension_hooks(
        &[(
            "ext-json".to_string(),
            ExtensionHookV1 {
                event: HookEventV1::PreToolUse,
                tool_pattern: None,
                command: "python".to_string(),
                args: vec!["-u".to_string(), py_json_deny],
                env_keys: Vec::new(),
                timeout_ms: Some(2_000),
                fail_closed: false,
            },
        )],
        HookEventV1::PreToolUse,
        tmp.path(),
        Some("write_file"),
        &json!({}),
        &limits,
    );
    assert_eq!(r_json.decision_kind, HookOutcomeKind::PolicyBlock);
    assert!(r_json.degraded_extensions.is_empty());

    // Exit 1 -> RuntimeError (ok=false, degraded, fail_closed=true denies with RuntimeError)
    let r_err = execute_extension_hooks(
        &[(
            "ext-err".to_string(),
            ExtensionHookV1 {
                event: HookEventV1::PreToolUse,
                tool_pattern: None,
                command: "python".to_string(),
                args: vec!["-u".to_string(), py_crash],
                env_keys: Vec::new(),
                timeout_ms: Some(2_000),
                fail_closed: true,
            },
        )],
        HookEventV1::PreToolUse,
        tmp.path(),
        Some("write_file"),
        &json!({}),
        &limits,
    );
    assert_eq!(r_err.decision_kind, HookOutcomeKind::RuntimeError);
    assert!(r_err.has_runtime_error());
    assert!(!r_err.has_policy_block());
    assert_eq!(r_err.degraded_extensions.len(), 1);
    assert_eq!(
        r_err.outcomes[0].error_kind,
        Some(HookErrorKind::NonZeroExit(1))
    );
    assert!(!r_err.outcomes[0].ok);
}

#[test]
fn hooks_v1_rejects_malformed_json_control_output_without_silent_swallow() {
    let tmp = tempdir().expect("tempdir");
    let py_bad_json = write_py_script(
        tmp.path(),
        "bad_json.py",
        "import sys\nsys.stdout.write('{not valid json')\n",
    );
    let py_bad_decision = write_py_script(
        tmp.path(),
        "bad_decision.py",
        "import sys, json\nsys.stdout.write(json.dumps({'decision':'maybe'}))\n",
    );

    let limits = HookExecutionLimits::default();
    let r1 = execute_extension_hooks(
        &[(
            "ext-bad-json".to_string(),
            ExtensionHookV1 {
                event: HookEventV1::PreToolUse,
                tool_pattern: None,
                command: "python".to_string(),
                args: vec!["-u".to_string(), py_bad_json],
                env_keys: Vec::new(),
                timeout_ms: Some(2_000),
                fail_closed: true,
            },
        )],
        HookEventV1::PreToolUse,
        tmp.path(),
        Some("read_file"),
        &json!({}),
        &limits,
    );
    assert_eq!(r1.decision_kind, HookOutcomeKind::RuntimeError);
    assert_eq!(
        r1.outcomes[0].error_kind,
        Some(HookErrorKind::MalformedOutput)
    );
    assert_eq!(r1.degraded_extensions.len(), 1);

    let r2 = execute_extension_hooks(
        &[(
            "ext-bad-dec".to_string(),
            ExtensionHookV1 {
                event: HookEventV1::PreToolUse,
                tool_pattern: None,
                command: "python".to_string(),
                args: vec!["-u".to_string(), py_bad_decision],
                env_keys: Vec::new(),
                timeout_ms: Some(2_000),
                fail_closed: false,
            },
        )],
        HookEventV1::PreToolUse,
        tmp.path(),
        Some("read_file"),
        &json!({}),
        &limits,
    );
    assert!(r2.has_runtime_error());
    assert_eq!(
        r2.outcomes[0].error_kind,
        Some(HookErrorKind::MalformedOutput)
    );
    assert_eq!(r2.degraded_extensions.len(), 1);
    // fail_closed = false isolates error without blocking tool call
    assert_eq!(r2.decision, HookDecision::Allow);
}

#[test]
fn hooks_v1_hard_truncates_timeout_and_never_blocks_main_loop() {
    let tmp = tempdir().expect("tempdir");
    let py_sleep = write_py_script(tmp.path(), "sleep_hook.py", "import time\ntime.sleep(30)\n");

    let started = Instant::now();
    let rep = execute_extension_hooks(
        &[(
            "ext-hang".to_string(),
            ExtensionHookV1 {
                event: HookEventV1::PreToolUse,
                tool_pattern: None,
                command: "python".to_string(),
                args: vec!["-u".to_string(), py_sleep],
                env_keys: Vec::new(),
                timeout_ms: Some(200),
                fail_closed: true,
            },
        )],
        HookEventV1::PreToolUse,
        tmp.path(),
        Some("run_command"),
        &json!({"padding": "p".repeat(128 * 1024)}),
        &HookExecutionLimits::default(),
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "hook timeout stalled main loop: {elapsed:?}"
    );
    assert_eq!(rep.decision_kind, HookOutcomeKind::RuntimeError);
    assert_eq!(rep.outcomes[0].error_kind, Some(HookErrorKind::TimedOut));
    assert_eq!(rep.degraded_extensions.len(), 1);
}

#[test]
fn hooks_v1_enforces_stdout_volume_hard_cap_and_redacts_secrets() {
    let tmp = tempdir().expect("tempdir");
    let py_spam = write_py_script(
        tmp.path(),
        "spam_hook.py",
        "import sys\nsample = 'sk' + '-' + ('a' * 24)\nsys.stdout.write('Bearer ' + sample + ' ' + ('X' * 50000))\nsys.stdout.flush()\n",
    );

    let rep = execute_extension_hooks(
        &[(
            "ext-spam".to_string(),
            ExtensionHookV1 {
                event: HookEventV1::PostToolUse,
                tool_pattern: None,
                command: "python".to_string(),
                args: vec!["-u".to_string(), py_spam],
                env_keys: Vec::new(),
                timeout_ms: Some(3_000),
                fail_closed: false,
            },
        )],
        HookEventV1::PostToolUse,
        tmp.path(),
        Some("read_file"),
        &json!({}),
        &HookExecutionLimits {
            default_timeout_ms: 3_000,
            max_output_bytes: 1024,
        },
    );
    assert_eq!(rep.outcomes.len(), 1);
    let outcome = &rep.outcomes[0];
    assert!(outcome.stdout_truncated, "expected stdout_truncated=true");
    assert_eq!(outcome.kind, HookOutcomeKind::Allow);
    let detail = outcome.detail.as_deref().unwrap_or("");
    let leaked_sample = format!("sk-{}", "a".repeat(24));
    assert!(
        !detail.contains(&leaked_sample),
        "secret leaked in hook detail: {detail}"
    );
    assert!(detail.contains("[REDACTED]"));
}
