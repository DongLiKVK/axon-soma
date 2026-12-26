#![forbid(unsafe_code)]

//! Offline loopback-mock end-to-end acceptance suite for Axon Soma Harness v3.

use std::convert::Infallible;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayClient, GatewayConfig, ProviderAuth, RetryPolicy};
use axon_ops_adapter::{ExecutorPolicy, PermissionMode, RuleBasedExecutorPolicy};
use axon_protocol::{
    AttachmentRef, CanonicalSegment, ExecDecision, GatewayRequest, PromptPlan, ProtocolVersion,
    SegmentKind, SessionMode, ToolAccessMode, ToolCallRequest, TrustTier, UsageProvenance,
    base64_encode,
};
use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::config::{PersistedGatewayConfig, SomaConfigV1};
use soma_core::headless::{
    EXIT_CONFIG_ERROR, EXIT_GATEWAY_ERROR, EXIT_OK, HeadlessOutputFormat, HeadlessRunArgs,
    execute_headless_run_with_env, format_report,
};
use soma_core::mcp_http::{McpHttpClient, McpHttpConfig};
use soma_core::process_manager::BackgroundProcessManager;
use soma_core::sandbox::SandboxProfile;
use soma_core::skills_discovery::{discover_skills, discover_workspace_instructions};
use soma_core::summarizer::GatewayFoldSummarizer;
use soma_core::{
    BridgeConfig, BridgeServerConfig, ConfigureGatewayRequest, CreateSessionRequest,
    ForkSessionRequest, GatewayApiFormat, InvokeToolRequest, ResolveApprovalRequest,
    RewindSessionRequest, SessionBridge, SubmitTurnRequest, UsageCallsResponse,
    WorkspacePermissionRules, start_bridge_server,
};
use tempfile::tempdir;
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

fn make_plan_with_segment(seg: CanonicalSegment, model: &str) -> PromptPlan {
    let prefix_sha256 = seg.content_sha256.clone();
    let prefix_bytes = seg.content.len() as u64;
    PromptPlan {
        plan_id: Uuid::new_v4(),
        session_id: "e2e-v3".to_string(),
        session_mode: SessionMode::ColdStart,
        model_id: model.to_string(),
        provider_id: "mock".to_string(),
        stable_prefix_segments: vec![],
        dynamic_suffix_segments: vec![seg],
        active_tools: vec![],
        prefix_bytes,
        prefix_sha256: prefix_sha256.clone(),
        plan_fingerprint: prefix_sha256,
        compile_duration_us: 1,
        reused_from_plan_id: None,
    }
}

async fn http_get_json<T: serde::de::DeserializeOwned>(base_url: &str, path: &str) -> T {
    let url: url::Url = format!("{base_url}{path}").parse().expect("url");
    let host = url.host_str().expect("host");
    let port = url.port_or_known_default().expect("port");
    let tcp = TcpStream::connect((host, port)).await.expect("connect");
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(tcp))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(http::header::HOST, format!("{host}:{port}"))
        .body(Full::new(Bytes::new()))
        .expect("req");
    let resp = sender.send_request(req).await.expect("send");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    serde_json::from_slice(&body).expect("json")
}

#[tokio::test]
async fn e2e_v3_retry_429_retry_after_recovers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let h = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let n = h.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::TOO_MANY_REQUESTS)
                                    .header("Retry-After", "0")
                                    .body(Full::new(Bytes::from_static(b"rate limited")))
                                    .unwrap(),
                            )
                        } else {
                            let sse = concat!(
                                "data: {\"id\":\"1\",\"model\":\"mock-gpt\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"recovered\"}}]}\n\n",
                                "data: {\"id\":\"1\",\"model\":\"mock-gpt\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
                                "data: [DONE]\n\n"
                            );
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "text/event-stream")
                                    .body(Full::new(Bytes::from(sse)))
                                    .unwrap(),
                            )
                        }
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let client = GatewayClient::new(GatewayConfig {
        provider_id: "mock".to_string(),
        endpoint_url: format!("http://{addr}/v1"),
        default_model: "mock-gpt".to_string(),
        auth: ProviderAuth::None,
        timeout_ms: 5_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    })
    .expect("client")
    .with_retry_policy(RetryPolicy {
        max_retries: 2,
        initial_backoff_ms: 5,
        max_backoff_ms: 20,
        jitter_ms: 0,
    });

    let seg = CanonicalSegment::new(
        "u1",
        SegmentKind::UserMessage,
        TrustTier::User,
        false,
        "hello",
        vec![],
    );
    let req = GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: "mock-gpt".to_string(),
        plan: make_plan_with_segment(seg, "mock-gpt"),
        stream: true,
        max_output_tokens: Some(64),
        temperature: None,
        reasoning_effort: None,
        thinking_budget_tokens: None,
    };

    let resp = client
        .send_openai_chat_stream_cancellable(&req, None, |_| {})
        .await
        .expect("retry should succeed");
    assert_eq!(resp.output_text, "recovered");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    task.abort();
}

#[tokio::test]
async fn e2e_v3_multimodal_and_reasoning_payloads() {
    let raw_png = b"\x89PNG\r\n\x1a\nfake";
    let b64 = base64_encode(raw_png);
    let att = AttachmentRef {
        id: "img1".to_string(),
        media_type: "image/png".to_string(),
        sha256: axon_protocol::sha256_hex(raw_png),
        byte_len: raw_png.len() as u64,
        uri: format!("data:image/png;base64,{b64}"),
        trust_tier: TrustTier::User,
        label: Some("demo.png".to_string()),
    };
    let dbg = format!("{att:?}");
    assert!(
        !dbg.contains(&b64),
        "AttachmentRef Debug must redact base64"
    );

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let path = req.uri().path().to_string();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        cap.lock().push(val);
                        let sse = if path.contains("messages") {
                            concat!(
                                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-mock\",\"usage\":{\"input_tokens\":5}}}\n\n",
                                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                            )
                        } else {
                            concat!(
                                "data: {\"id\":\"1\",\"model\":\"o-mock\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
                                "data: [DONE]\n\n"
                            )
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let client = GatewayClient::new(GatewayConfig {
        provider_id: "mock".to_string(),
        endpoint_url: format!("http://{addr}"),
        default_model: "m".to_string(),
        auth: ProviderAuth::None,
        timeout_ms: 5_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    })
    .expect("client");

    let seg = CanonicalSegment::new(
        "u1",
        SegmentKind::UserMessage,
        TrustTier::User,
        false,
        "describe image",
        vec![att],
    );
    let oai_req = GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: "o-mock".to_string(),
        plan: make_plan_with_segment(seg.clone(), "o-mock"),
        stream: true,
        max_output_tokens: Some(128),
        temperature: None,
        reasoning_effort: Some("high".to_string()),
        thinking_budget_tokens: None,
    };
    let _ = client
        .send_openai_chat_stream_cancellable(&oai_req, None, |_| {})
        .await
        .expect("openai");

    let ant_req = GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: "claude-mock".to_string(),
        plan: make_plan_with_segment(seg, "claude-mock"),
        stream: true,
        max_output_tokens: Some(512),
        temperature: None,
        reasoning_effort: None,
        thinking_budget_tokens: Some(2048),
    };
    let _ = client
        .send_anthropic_messages_stream_cancellable(&ant_req, None, |_| {})
        .await
        .expect("anthropic");

    let payloads = captured.lock();
    assert_eq!(payloads.len(), 2);
    assert_eq!(payloads[0]["reasoning_effort"], "high");
    assert!(
        payloads[0]["messages"][0]["content"]
            .to_string()
            .contains("image_url")
    );
    assert_eq!(payloads[1]["thinking"]["budget_tokens"], 2048);
    assert!(payloads[1]["max_tokens"].as_u64().unwrap() > 2048);
    assert!(
        payloads[1]["messages"][0]["content"]
            .to_string()
            .contains("\"type\":\"image\"")
    );
    task.abort();
}

#[tokio::test]
async fn e2e_v3_gateway_fold_summarizer_and_fallback() {
    let ok_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let ok_addr = ok_listener.local_addr().expect("addr");
    let ok_task = tokio::spawn(async move {
        if let Ok((stream, _)) = ok_listener.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(|_req: Request<Incoming>| async {
                let sse = concat!(
                    "data: {\"id\":\"s\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"- Goal: ship v3\\n- Next: verify\"}}]}\n\n",
                    "data: {\"id\":\"s\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8}}\n\n",
                    "data: [DONE]\n\n"
                );
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(Full::new(Bytes::from(sse)))
                        .unwrap(),
                )
            });
            let _ = server_http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let err_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let err_addr = err_listener.local_addr().expect("addr");
    let err_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = err_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|_req: Request<Incoming>| async {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::INTERNAL_SERVER_ERROR)
                            .body(Full::new(Bytes::from_static(b"boom")))
                            .unwrap(),
                    )
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let req = axon_live_cut::FoldSummaryRequest {
        session_id: "sum-1".to_string(),
        turn_index: 2,
        title_hint: Some("checkpoint".to_string()),
        segments: vec![CanonicalSegment::new(
            "a1",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "implement harness v3",
            vec![],
        )],
        max_summary_bytes: 2048,
    };

    let ok_client = GatewayClient::new(GatewayConfig {
        provider_id: "mock".to_string(),
        endpoint_url: format!("http://{ok_addr}/v1"),
        default_model: "m".to_string(),
        auth: ProviderAuth::None,
        timeout_ms: 5_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    })
    .unwrap();
    let (res, usage, used_fallback) =
        GatewayFoldSummarizer::new(ok_client, GatewayApiFormat::OpenaiCompat, "m")
            .summarize_with_fallback(&req, None)
            .await;
    assert!(!used_fallback);
    assert!(usage.is_some());
    assert!(res.summary.contains("Goal: ship v3"));

    let err_client = GatewayClient::new(GatewayConfig {
        provider_id: "mock".to_string(),
        endpoint_url: format!("http://{err_addr}/v1"),
        default_model: "m".to_string(),
        auth: ProviderAuth::None,
        timeout_ms: 2_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    })
    .unwrap()
    .with_retry_policy(RetryPolicy::disabled());
    let (fb_res, fb_usage, fb_used) =
        GatewayFoldSummarizer::new(err_client, GatewayApiFormat::OpenaiCompat, "m")
            .summarize_with_fallback(&req, None)
            .await;
    assert!(fb_used);
    assert!(fb_usage.is_none());
    assert!(fb_res.summary.contains("checkpoint"));
    ok_task.abort();
    err_task.abort();
}

#[tokio::test]
async fn e2e_v3_edit_file_rewind_and_fork() {
    let data_dir = tempdir().expect("data dir");
    let ws = tempdir().expect("ws");
    let target = ws.path().join("note.txt");
    fs::write(&target, "original line\n").expect("seed");

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open");
    bridge
        .create_session(CreateSessionRequest {
            session_id: "rw-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .expect("create");

    let pending = bridge
        .invoke_tool_async(
            "rw-1",
            InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: json!({
                    "path": "note.txt",
                    "old_str": "original line",
                    "new_str": "modified line"
                }),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("invoke");
    let approval_id = pending.approval.expect("approval").approval_id;
    let _ = bridge
        .resolve_approval(
            "rw-1",
            &approval_id,
            ResolveApprovalRequest {
                approve: true,
                scope: soma_core::ApprovalScope::Once,
                reason: None,
                continue_turn: Some(false),
                timestamp_ms: 3,
            },
        )
        .await
        .expect("approve");
    assert_eq!(fs::read_to_string(&target).unwrap(), "modified line\n");

    let cps = bridge.list_checkpoints("rw-1").expect("checkpoints");
    assert!(!cps.is_empty());
    let cp_id = cps[0].checkpoint_id.clone();

    let preview = bridge
        .rewind_session(
            "rw-1",
            RewindSessionRequest {
                checkpoint_id: cp_id.clone(),
                preview: true,
            },
        )
        .expect("preview");
    assert!(preview.restore_preview.is_some());

    let _ = bridge
        .rewind_session(
            "rw-1",
            RewindSessionRequest {
                checkpoint_id: cp_id,
                preview: false,
            },
        )
        .expect("rewind");
    assert_eq!(fs::read_to_string(&target).unwrap(), "original line\n");

    let forked = bridge
        .fork_session(
            "rw-1",
            ForkSessionRequest {
                target_turn: 1,
                new_session_id: "rw-fork".to_string(),
                timestamp_ms: 4,
            },
        )
        .expect("fork");
    assert_eq!(forked.session_id, "rw-fork");
    let _ = bridge
        .submit_turn(
            "rw-fork",
            SubmitTurnRequest {
                content: "diverged".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: true,
                stream: false,
                max_tool_rounds: None,
                attachment_ids: vec![],
                timestamp_ms: 5,
            },
        )
        .await
        .expect("fork turn");
    let orig_detail = bridge.resume_session("rw-1").unwrap();
    let fork_detail = bridge.resume_session("rw-fork").unwrap();
    assert_ne!(orig_detail.records.len(), fork_detail.records.len());
}

#[tokio::test]
async fn e2e_v3_multilevel_agents_md_skills_and_load_skill() {
    let data_dir = tempdir().expect("data dir");
    let ws = tempdir().expect("ws");
    fs::write(ws.path().join("AGENTS.md"), "Root rule: keep pure Rust.").unwrap();
    let sub = ws.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("CLAUDE.md"), "Sub rule: test edge cases.").unwrap();

    let skill_dir = ws.path().join(".soma").join("skills").join("demo");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\n\nFollow the demo checklist.",
    )
    .unwrap();

    let inst = discover_workspace_instructions(ws.path(), None, 8192);
    assert!(inst.combined_prompt.contains("Root rule"));
    assert!(inst.combined_prompt.contains("Sub rule"));

    let skills = discover_skills(ws.path(), None);
    assert!(skills.iter().any(|s| s.name == "demo"));

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "sk-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    let loaded = bridge
        .invoke_tool_async(
            "sk-1",
            InvokeToolRequest {
                tool_name: "load_skill".to_string(),
                arguments: json!({ "name": "demo" }),
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap();
    let res = loaded.result.unwrap();
    assert!(res.ok);
    assert!(
        res.output
            .to_string()
            .contains("Follow the demo checklist.")
    );
}

#[test]
fn e2e_v3_config_permissions_persistence_and_guard() {
    let data_dir = tempdir().expect("data dir");
    let ws = tempdir().expect("ws");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();

    let synthetic_secret_like =
        format!("{}{}", concat!("s", "k", "-"), "testvalue1234567890123456");
    let bad_cfg = SomaConfigV1 {
        gateway: Some(PersistedGatewayConfig {
            provider_id: "openai".to_string(),
            endpoint_url: "https://api.openai.com/v1".to_string(),
            default_model: "gpt-4o-mini".to_string(),
            api_format: GatewayApiFormat::OpenaiCompat,
            api_key_env: Some(synthetic_secret_like),
            timeout_ms: Some(30_000),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        }),
        ..SomaConfigV1::default()
    };
    assert!(bridge.save_config(bad_cfg).is_err());

    let good_cfg = SomaConfigV1 {
        gateway: Some(PersistedGatewayConfig {
            provider_id: "openai".to_string(),
            endpoint_url: "https://api.openai.com/v1".to_string(),
            default_model: "gpt-4o-mini".to_string(),
            api_format: GatewayApiFormat::OpenaiCompat,
            api_key_env: Some("MY_SAFE_ENV_NAME".to_string()),
            timeout_ms: Some(30_000),
            reasoning_effort: Some("medium".to_string()),
            thinking_budget_tokens: None,
        }),
        ..SomaConfigV1::default()
    };
    let saved_view = bridge.save_config(good_cfg).expect("save valid cfg");
    assert_eq!(
        saved_view.config.gateway.unwrap().api_key_env.as_deref(),
        Some("MY_SAFE_ENV_NAME")
    );

    let rules = WorkspacePermissionRules {
        allow_tools: vec!["run_command".to_string()],
        deny_command_prefixes: vec!["rm -rf".to_string(), "git push --force".to_string()],
        ..WorkspacePermissionRules::default()
    };
    let saved_rules = bridge.save_permission_rules(rules.clone()).unwrap();
    assert_eq!(saved_rules, rules);

    let mut policy = RuleBasedExecutorPolicy {
        permission_mode: PermissionMode::AutoEdit,
        ..RuleBasedExecutorPolicy::default()
    };
    policy.apply_workspace_rules(rules);
    let decision = policy.evaluate(&ToolCallRequest {
        call_id: "c1".to_string(),
        tool_name: "run_command".to_string(),
        arguments: json!({ "command": "echo ok && rm -rf /tmp/x" }),
        access_mode: ToolAccessMode::Mutating,
        timeout_ms: None,
    });
    assert!(matches!(decision, ExecDecision::Deny { .. }));
}

#[tokio::test]
async fn e2e_v3_http_mcp_tool_call_and_disconnect_isolation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let rpc: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let id = rpc.get("id").cloned().unwrap_or(json!(1));
                    let method = rpc["method"].as_str().unwrap_or("");
                    let result = match method {
                        "initialize" => {
                            json!({ "protocolVersion": "2024-11-05", "capabilities": {} })
                        }
                        "tools/list" => {
                            json!({ "tools": [{ "name": "ping", "description": "Ping", "inputSchema": { "type": "object" } }] })
                        }
                        "tools/call" => {
                            json!({ "content": [{ "type": "text", "text": "pong" }], "isError": false })
                        }
                        _ => json!({}),
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "application/json")
                            .header("Mcp-Session-Id", "sess-http-1")
                            .body(Full::new(Bytes::from(
                                serde_json::to_vec(
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                )
                                .unwrap(),
                            )))
                            .unwrap(),
                    )
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let client = McpHttpClient::new_with_env_lookup(
        McpHttpConfig {
            name: "demo-http".to_string(),
            url: format!("http://{addr}/mcp"),
            auth_env: None,
            timeout_ms: Some(3_000),
            read_only_hint: true,
        },
        |_| None,
    )
    .expect("client");
    client.initialize().await.expect("init");
    assert_eq!(client.session_id().as_deref(), Some("sess-http-1"));
    let tools = client.list_tools().await.expect("list_tools");
    assert_eq!(tools.len(), 1);
    let out = client.call_tool("ping", json!({})).await.expect("call");
    assert!(out.ok);
    assert!(out.output_text.contains("pong"));

    task.abort();
    let after_drop = client.call_tool("ping", json!({})).await;
    assert!(after_drop.is_err());
}

#[test]
fn e2e_v3_background_process_lifecycle() {
    let ws = tempdir().expect("ws");
    let mgr = BackgroundProcessManager::new();
    let fast_cmd = "echo harness-v3-bg-ok";
    let fast = mgr
        .start(
            "bg-s",
            ws.path(),
            fast_cmd,
            SandboxProfile::WorkspaceStandard,
        )
        .expect("start fast");
    let mut saw_exit = false;
    for _ in 0..40 {
        let st = mgr.status(&fast.proc_id, 20).expect("status");
        if !st.info.running {
            assert_eq!(st.info.exit_code, Some(0));
            assert!(st.stdout_tail.contains("harness-v3-bg-ok"));
            saw_exit = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(saw_exit, "fast background command should complete");

    let long_cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "ping -n 30 127.0.0.1 >nul"
    } else {
        "sleep 30"
    };
    let long = mgr
        .start(
            "bg-s",
            ws.path(),
            long_cmd,
            SandboxProfile::WorkspaceStandard,
        )
        .expect("start long");
    assert!(
        mgr.list(Some("bg-s"))
            .iter()
            .any(|p| p.proc_id == long.proc_id)
    );
    let stopped = mgr.stop(&long.proc_id).expect("stop");
    assert!(!stopped.running);
    drop(mgr);
}

#[tokio::test]
async fn e2e_v3_headless_cli_jsonl_and_exit_codes() {
    let data = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let base = || HeadlessRunArgs {
        prompt: None,
        prompt_file: None,
        workspace: Some(ws.path().to_path_buf()),
        data_dir: data.path().to_path_buf(),
        session: None,
        permission_mode: Some("plan_only".to_string()),
        model: None,
        max_rounds: None,
        timeout_secs: Some(30),
        output_format: HeadlessOutputFormat::Jsonl,
        no_engine: true,
        continue_latest: false,
        resume: None,
        worktree: None,
        allowed_tools: Vec::new(),
        disallowed_tools: Vec::new(),
        max_budget_usd: None,
        json_schema: None,
    };

    let missing = execute_headless_run_with_env(base(), None, |_| None).await;
    assert_eq!(missing.exit_code, EXIT_CONFIG_ERROR);

    let mut bad_mode = base();
    bad_mode.prompt = Some("hi".to_string());
    bad_mode.permission_mode = Some("invalid_mode".to_string());
    let bad = execute_headless_run_with_env(bad_mode, None, |_| None).await;
    assert_eq!(bad.exit_code, EXIT_CONFIG_ERROR);

    let mut dry = base();
    dry.prompt = Some("dry check".to_string());
    let dry_rep = execute_headless_run_with_env(dry, None, |_| None).await;
    assert_eq!(dry_rep.exit_code, EXIT_OK);
    assert!(dry_rep.dry_run);
    let jsonl = format_report(&dry_rep, HeadlessOutputFormat::Jsonl);
    assert!(jsonl.contains("\"event\":\"turn_start\""));
    assert!(jsonl.contains("\"event\":\"final\""));

    let mut live_no_gw = base();
    live_no_gw.prompt = Some("run".to_string());
    live_no_gw.permission_mode = Some("safe_auto".to_string());
    let no_gw = execute_headless_run_with_env(live_no_gw, None, |_| None).await;
    assert_eq!(no_gw.exit_code, EXIT_GATEWAY_ERROR);
}

#[tokio::test]
async fn e2e_v3_usage_calls_ledger_and_route() {
    let gw_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let gw_addr = gw_listener.local_addr().expect("addr");
    let gw_task = tokio::spawn(async move {
        if let Ok((stream, _)) = gw_listener.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(|_req: Request<Incoming>| async {
                let sse = concat!(
                    "data: {\"id\":\"u\",\"model\":\"ledger-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"accounted\"}}]}\n\n",
                    "data: {\"id\":\"u\",\"model\":\"ledger-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":25,\"prompt_tokens_details\":{\"cached_tokens\":60}}}\n\n",
                    "data: [DONE]\n\n"
                );
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(Full::new(Bytes::from(sse)))
                        .unwrap(),
                )
            });
            let _ = server_http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let data = tempdir().expect("data");
    let ws = tempdir().expect("ws");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("mock".to_string()),
            endpoint_url: Some(format!("http://{gw_addr}/v1")),
            default_model: Some("ledger-model".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            api_key: None,
            api_key_env: None,
            timeout_ms: Some(5_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "uc-1".to_string(),
            model_id: "ledger-model".to_string(),
            provider_id: "mock".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let handle = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("server");

    let out = bridge
        .submit_turn(
            "uc-1",
            SubmitTurnRequest {
                content: "count me".to_string(),
                requested_tool_names: vec![],
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: None,
                attachment_ids: vec![],
                timestamp_ms: 2,
            },
        )
        .await
        .expect("turn");
    assert_eq!(out.output_text.as_deref(), Some("accounted"));

    let resp: UsageCallsResponse =
        http_get_json(&handle.base_url(), "/v1/sessions/uc-1/usage-calls").await;
    assert_eq!(resp.calls.len(), 1);
    assert_eq!(resp.calls[0].model_id, "ledger-model");
    assert_eq!(resp.calls[0].input_tokens, Some(100));
    assert_eq!(resp.calls[0].cached_input_tokens, Some(60));
    assert_eq!(resp.calls[0].output_tokens, Some(25));
    assert_eq!(resp.breakdown.simulated_calls, 1);
    assert_eq!(resp.breakdown.real_billed_calls, 0);

    handle.shutdown();
    gw_task.abort();
}
