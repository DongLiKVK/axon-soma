use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axon_protocol::{
    CanonicalSegment, GatewayRequest, PromptPlan, ProtocolVersion, SegmentKind, SessionMode,
    ToolAccessMode, ToolCallMeta, ToolSchema, TrustTier, UsageProvenance, sha256_hex,
};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::{
    CancelToken, CircuitBreakerConfig, GatewayClient, GatewayConfig, GatewayError, ModelTier,
    ModelTierRouter, OpenAiStreamDelta, ProviderAuth, RetryPolicy, RouteTarget, TierConfig,
    WireProtocol, derive_prompt_cache_key, extract_reasoning_tokens,
};

fn cfg_with_secret(
    provider_id: &str,
    endpoint_url: String,
    model: &str,
    secret: &str,
) -> GatewayConfig {
    GatewayConfig {
        provider_id: provider_id.to_string(),
        endpoint_url,
        default_model: model.to_string(),
        auth: ProviderAuth::Bearer(secret.to_string()),
        timeout_ms: 2_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    }
}

fn mk_tool(name: &str, schema: Value) -> ToolSchema {
    ToolSchema {
        name: name.to_string(),
        description: format!("Tool {name}"),
        access_mode: ToolAccessMode::ReadOnly,
        input_schema: schema,
        idempotent: true,
    }
}

fn mk_plan(
    session_id: &str,
    stable: Vec<CanonicalSegment>,
    dynamic: Vec<CanonicalSegment>,
    tools: Vec<ToolSchema>,
) -> PromptPlan {
    let joined: String = stable.iter().map(|s| s.content.as_str()).collect();
    let digest = sha256_hex(joined.as_bytes());
    PromptPlan {
        plan_id: Uuid::new_v4(),
        session_id: session_id.to_string(),
        session_mode: SessionMode::WarmSession,
        model_id: "base-model".to_string(),
        provider_id: "base-provider".to_string(),
        stable_prefix_segments: stable,
        dynamic_suffix_segments: dynamic,
        active_tools: tools,
        prefix_bytes: joined.len() as u64,
        prefix_sha256: digest.clone(),
        plan_fingerprint: digest,
        compile_duration_us: 10,
        reused_from_plan_id: None,
    }
}

fn mk_request(plan: PromptPlan, model: &str) -> GatewayRequest {
    GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: model.to_string(),
        plan,
        stream: true,
        max_output_tokens: Some(256),
        temperature: Some(0.0),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    }
}

type CapturedRequests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

async fn spawn_capture_server<F>(
    handler: F,
) -> (String, CapturedRequests, tokio::task::JoinHandle<()>)
where
    F: Fn(&str, &Value) -> Response<Full<Bytes>> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let captured: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);
    let handler = Arc::new(handler);

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap_inner = Arc::clone(&cap);
                    let h_inner = Arc::clone(&h);
                    async move {
                        let path = req.uri().path().to_string();
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .expect("collect body")
                            .to_bytes();
                        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        cap_inner
                            .lock()
                            .expect("lock")
                            .push((path.clone(), bytes.to_vec()));
                        Ok::<_, Infallible>(h_inner(&path, &parsed))
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), captured, task)
}

fn ok_sse(body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Full::new(Bytes::from(body)))
        .expect("sse response")
}

fn status_resp(code: u16, body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::from_u16(code).expect("valid status"))
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .expect("status response")
}

fn count_all_cache_control(payload: &Value) -> usize {
    let mut n = 0usize;
    for key in ["tools", "system"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for item in arr {
                if item.get("cache_control").is_some() {
                    n += 1;
                }
            }
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if block.get("cache_control").is_some() {
                        n += 1;
                    }
                }
            }
        }
    }
    n
}

// ---------------------------------------------------------------------------
// 1. OpenAI Chat & Responses Prompt Cache Optimization
// ---------------------------------------------------------------------------

#[test]
fn derive_prompt_cache_key_determinism_length_and_empty_prefix() {
    let plan_a = mk_plan(
        "sess-alpha",
        vec![CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "sys",
            vec![],
        )],
        vec![],
        vec![],
    );
    let key1 = derive_prompt_cache_key(&plan_a).expect("key derived");
    let key2 = derive_prompt_cache_key(&plan_a).expect("key derived");
    assert_eq!(key1, key2);
    assert_eq!(key1.len(), 54);
    assert!(key1.len() <= 64);
    assert!(key1.ends_with(&plan_a.prefix_sha256[..32]));

    let mut plan_other_session = plan_a.clone();
    plan_other_session.session_id = "sess-beta".to_string();
    assert_ne!(
        derive_prompt_cache_key(&plan_other_session),
        Some(key1.clone())
    );

    let mut plan_other_prefix = plan_a.clone();
    plan_other_prefix.prefix_sha256 = sha256_hex(b"different");
    assert_ne!(derive_prompt_cache_key(&plan_other_prefix), Some(key1));

    let mut empty_prefix = plan_a;
    empty_prefix.prefix_sha256 = "   ".to_string();
    assert_eq!(derive_prompt_cache_key(&empty_prefix), None);
}

#[tokio::test]
async fn openai_chat_prompt_cache_key_enabled_and_disabled() {
    let (base_url, captured, server) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;

    let plan = mk_plan(
        "sess-key-toggle",
        vec![CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "System prompt",
            vec![],
        )],
        vec![],
        vec![],
    );
    let expected_key = derive_prompt_cache_key(&plan).expect("expected key");
    let req = mk_request(plan, "gpt-5");

    let client_on =
        GatewayClient::new(cfg_with_secret("oai", base_url.clone(), "gpt-5", "sk-test"))
            .expect("client");
    assert!(client_on.prompt_cache_key_enabled());
    client_on
        .send_openai_chat_stream(&req, |_| {})
        .await
        .expect("on request ok");

    let client_off = GatewayClient::new(cfg_with_secret("oai", base_url, "gpt-5", "sk-test"))
        .expect("client")
        .with_prompt_cache_key_enabled(false);
    assert!(!client_off.prompt_cache_key_enabled());
    client_off
        .send_openai_chat_stream(&req, |_| {})
        .await
        .expect("off request ok");

    let cap = captured.lock().expect("lock");
    assert_eq!(cap.len(), 2);
    let p_on: Value = serde_json::from_slice(&cap[0].1).expect("json");
    let p_off: Value = serde_json::from_slice(&cap[1].1).expect("json");
    assert_eq!(p_on["prompt_cache_key"], json!(expected_key));
    assert!(p_off.get("prompt_cache_key").is_none());

    server.abort();
}

#[tokio::test]
async fn openai_chat_tool_permutation_and_crlf_produce_identical_wire_bytes() {
    let (base_url, captured, server) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;

    let mut schema_a = serde_json::Map::new();
    schema_a.insert("z_prop".to_string(), json!({"type": "string"}));
    schema_a.insert("a_prop".to_string(), json!({"type": "number"}));
    let mut schema_b = serde_json::Map::new();
    schema_b.insert("a_prop".to_string(), json!({"type": "number"}));
    schema_b.insert("z_prop".to_string(), json!({"type": "string"}));

    let t_read_1 = mk_tool("read_file", Value::Object(schema_a));
    let t_read_2 = mk_tool("read_file", Value::Object(schema_b));
    let t_grep = mk_tool("grep_search", json!({"type": "object"}));

    let plan_1 = mk_plan(
        "sess-canon",
        vec![CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "line1\r\nline2\r\n",
            vec![],
        )],
        vec![],
        vec![t_read_1, t_grep.clone()],
    );
    let mut plan_2 = mk_plan(
        "sess-canon",
        vec![CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "line1\nline2\n",
            vec![],
        )],
        vec![],
        vec![t_read_2, t_grep],
    );
    plan_2.prefix_sha256 = plan_1.prefix_sha256.clone();

    let client =
        GatewayClient::new(cfg_with_secret("oai", base_url, "gpt-5", "sk-test")).expect("client");
    client
        .send_openai_chat_stream(&mk_request(plan_1, "gpt-5"), |_| {})
        .await
        .expect("req1");
    client
        .send_openai_chat_stream(&mk_request(plan_2, "gpt-5"), |_| {})
        .await
        .expect("req2");

    let cap = captured.lock().expect("lock");
    assert_eq!(cap.len(), 2);
    assert_eq!(
        cap[0].1, cap[1].1,
        "wire bytes must match identically across schema key orders and CRLF/LF while preserving append-only tool order"
    );

    let parsed: Value = serde_json::from_slice(&cap[0].1).expect("json");
    assert_eq!(parsed["tools"][0]["function"]["name"], "read_file");
    assert_eq!(parsed["tools"][1]["function"]["name"], "grep_search");

    server.abort();
}

#[tokio::test]
async fn openai_responses_emits_prompt_cache_key_and_sorted_tools() {
    let (base_url, captured, server) = spawn_capture_server(|_, _| {
        ok_sse("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"model\":\"gpt-5\"}}\n\n")
    })
    .await;

    let plan = mk_plan(
        "sess-resp",
        vec![CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "Rules",
            vec![],
        )],
        vec![],
        vec![
            mk_tool("zebra_tool", json!({"type": "object"})),
            mk_tool("alpha_tool", json!({"type": "object"})),
        ],
    );
    let expected_key = derive_prompt_cache_key(&plan).expect("expected key");
    let client = GatewayClient::new(cfg_with_secret("oai", base_url.clone(), "gpt-5", "sk-test"))
        .expect("client");
    client
        .send_openai_responses_stream_cancellable(&mk_request(plan.clone(), "gpt-5"), None, |_| {})
        .await
        .expect("responses on ok");

    let client_off = GatewayClient::new(cfg_with_secret("oai", base_url, "gpt-5", "sk-test"))
        .expect("client")
        .with_prompt_cache_key_enabled(false);
    client_off
        .send_openai_responses_stream_cancellable(&mk_request(plan, "gpt-5"), None, |_| {})
        .await
        .expect("responses off ok");

    let cap = captured.lock().expect("lock");
    let p_on: Value = serde_json::from_slice(&cap[0].1).expect("json");
    let p_off: Value = serde_json::from_slice(&cap[1].1).expect("json");
    assert_eq!(p_on["prompt_cache_key"], json!(expected_key));
    assert!(p_off.get("prompt_cache_key").is_none());
    assert_eq!(p_on["tools"][0]["name"], "zebra_tool");
    assert_eq!(p_on["tools"][1]["name"], "alpha_tool");

    server.abort();
}

// ---------------------------------------------------------------------------
// 2. Anthropic 3-Tier Breakpoints (tools + system + tail <= 4)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_three_tier_breakpoints_tools_system_and_tail_cap_four() {
    let (base_url, captured, server) = spawn_capture_server(|_, _| {
        ok_sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
    })
    .await;

    let mut asst = CanonicalSegment::new(
        "a1",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        true,
        "Running read_file",
        vec![],
    );
    asst.tool_calls = vec![ToolCallMeta {
        call_id: "toolu_1".to_string(),
        tool_name: "read_file".to_string(),
        arguments_json: r#"{"z":1,"a":2}"#.to_string(),
    }];
    let mut tool_out = CanonicalSegment::new(
        "t1",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        true,
        "contents",
        vec![],
    );
    tool_out.tool_call_id = Some("toolu_1".to_string());
    tool_out.tool_name = Some("read_file".to_string());

    let plan = mk_plan(
        "sess-anth",
        vec![
            CanonicalSegment::new(
                "sys-1",
                SegmentKind::System,
                TrustTier::User,
                true,
                "s1",
                vec![],
            ),
            CanonicalSegment::new(
                "sys-2",
                SegmentKind::Developer,
                TrustTier::User,
                true,
                "s2",
                vec![],
            ),
            CanonicalSegment::new(
                "u1",
                SegmentKind::UserMessage,
                TrustTier::User,
                true,
                "u1",
                vec![],
            ),
            asst,
            tool_out,
        ],
        vec![CanonicalSegment::new(
            "u2",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "u2",
            vec![],
        )],
        vec![
            mk_tool("zeta_tool", json!({"type": "object"})),
            mk_tool("read_file", json!({"type": "object"})),
        ],
    );

    let client = GatewayClient::new(cfg_with_secret(
        "anth",
        base_url,
        "claude-sonnet-4-5",
        "sk-ant",
    ))
    .expect("client");
    client
        .send_anthropic_messages_stream(&mk_request(plan, "claude-sonnet-4-5"), |_| {})
        .await
        .expect("anthropic ok");

    let cap = captured.lock().expect("lock");
    let payload: Value = serde_json::from_slice(&cap[0].1).expect("json");
    assert_eq!(count_all_cache_control(&payload), 4);

    // Tier 1: append-only tools tail (read_file)
    assert_eq!(payload["tools"][0]["name"], "zeta_tool");
    assert!(payload["tools"][0].get("cache_control").is_none());
    assert_eq!(payload["tools"][1]["name"], "read_file");
    assert_eq!(payload["tools"][1]["cache_control"]["type"], "ephemeral");

    // Tier 2: system tail (sys-2)
    assert!(payload["system"][0].get("cache_control").is_none());
    assert_eq!(payload["system"][1]["cache_control"]["type"], "ephemeral");

    // Tier 3: last 2 stable message targets (asst tool_use + tool_result)
    assert!(
        payload["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
    assert_eq!(
        payload["messages"][1]["content"][1]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        payload["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    // Dynamic suffix u2 has no cache_control
    assert!(
        payload["messages"][2]["content"][1]
            .get("cache_control")
            .is_none()
    );

    server.abort();
}

#[tokio::test]
async fn anthropic_breakpoints_without_tools_places_system_and_three_messages() {
    let (base_url, captured, server) = spawn_capture_server(|_, _| {
        ok_sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
    })
    .await;

    let plan = mk_plan(
        "sess-no-tools",
        vec![
            CanonicalSegment::new(
                "sys",
                SegmentKind::System,
                TrustTier::User,
                true,
                "sys",
                vec![],
            ),
            CanonicalSegment::new(
                "u1",
                SegmentKind::UserMessage,
                TrustTier::User,
                true,
                "u1",
                vec![],
            ),
            CanonicalSegment::new(
                "a1",
                SegmentKind::AssistantMessage,
                TrustTier::Agent,
                true,
                "a1",
                vec![],
            ),
            CanonicalSegment::new(
                "u2",
                SegmentKind::UserMessage,
                TrustTier::User,
                true,
                "u2",
                vec![],
            ),
        ],
        vec![],
        vec![],
    );

    let client = GatewayClient::new(cfg_with_secret(
        "anth",
        base_url,
        "claude-sonnet-4-5",
        "sk-ant",
    ))
    .expect("client");
    client
        .send_anthropic_messages_stream(&mk_request(plan, "claude-sonnet-4-5"), |_| {})
        .await
        .expect("ok");

    let cap = captured.lock().expect("lock");
    let payload: Value = serde_json::from_slice(&cap[0].1).expect("json");
    assert_eq!(count_all_cache_control(&payload), 4);
    assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        payload["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        payload["messages"][1]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        payload["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );

    server.abort();
}

#[tokio::test]
async fn anthropic_breakpoints_without_system_places_tools_and_three_messages() {
    let (base_url, captured, server) = spawn_capture_server(|_, _| {
        ok_sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
    })
    .await;

    let plan = mk_plan(
        "sess-no-sys",
        vec![
            CanonicalSegment::new(
                "u1",
                SegmentKind::UserMessage,
                TrustTier::User,
                true,
                "u1",
                vec![],
            ),
            CanonicalSegment::new(
                "a1",
                SegmentKind::AssistantMessage,
                TrustTier::Agent,
                true,
                "a1",
                vec![],
            ),
            CanonicalSegment::new(
                "u2",
                SegmentKind::UserMessage,
                TrustTier::User,
                true,
                "u2",
                vec![],
            ),
        ],
        vec![],
        vec![mk_tool("read_file", json!({"type": "object"}))],
    );

    let client = GatewayClient::new(cfg_with_secret(
        "anth",
        base_url,
        "claude-sonnet-4-5",
        "sk-ant",
    ))
    .expect("client");
    client
        .send_anthropic_messages_stream(&mk_request(plan, "claude-sonnet-4-5"), |_| {})
        .await
        .expect("ok");

    let cap = captured.lock().expect("lock");
    let payload: Value = serde_json::from_slice(&cap[0].1).expect("json");
    assert_eq!(count_all_cache_control(&payload), 4);
    assert!(payload.get("system").is_none());
    assert_eq!(payload["tools"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        payload["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        payload["messages"][1]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        payload["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );

    server.abort();
}

// ---------------------------------------------------------------------------
// 3. Gemini Native Stabilization & Usage Parsing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn gemini_sorts_function_declarations_and_stabilizes_system_instruction() {
    let (base_url, captured, server) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n")
    })
    .await;

    let mut schema_1 = serde_json::Map::new();
    schema_1.insert("z_key".to_string(), json!("v1"));
    schema_1.insert("a_key".to_string(), json!("v2"));
    let mut schema_2 = serde_json::Map::new();
    schema_2.insert("a_key".to_string(), json!("v2"));
    schema_2.insert("z_key".to_string(), json!("v1"));

    let plan_1 = mk_plan(
        "sess-gem",
        vec![CanonicalSegment::new(
            "sys",
            SegmentKind::System,
            TrustTier::User,
            true,
            "Rule 1\r\nRule 2",
            vec![],
        )],
        vec![],
        vec![
            mk_tool("zeta", Value::Object(schema_1)),
            mk_tool("alpha", json!({"type": "object"})),
        ],
    );
    let plan_2 = mk_plan(
        "sess-gem",
        vec![CanonicalSegment::new(
            "sys",
            SegmentKind::System,
            TrustTier::User,
            true,
            "Rule 1\nRule 2",
            vec![],
        )],
        vec![],
        vec![
            mk_tool("zeta", Value::Object(schema_2)),
            mk_tool("alpha", json!({"type": "object"})),
        ],
    );

    let client = GatewayClient::new(cfg_with_secret(
        "gem",
        format!("{base_url}/v1beta"),
        "gemini-2.5-pro",
        "gm-key",
    ))
    .expect("client");
    client
        .send_gemini_stream_cancellable(&mk_request(plan_1, "gemini-2.5-pro"), None, |_| {})
        .await
        .expect("req1");
    client
        .send_gemini_stream_cancellable(&mk_request(plan_2, "gemini-2.5-pro"), None, |_| {})
        .await
        .expect("req2");

    let cap = captured.lock().expect("lock");
    assert_eq!(cap.len(), 2);
    assert_eq!(
        cap[0].1, cap[1].1,
        "Gemini wire bytes must be byte-identical"
    );

    let payload: Value = serde_json::from_slice(&cap[0].1).expect("json");
    assert_eq!(
        payload["systemInstruction"]["parts"][0]["text"],
        "Rule 1\nRule 2"
    );
    assert_eq!(
        payload["tools"][0]["functionDeclarations"][0]["name"],
        "zeta"
    );
    assert_eq!(
        payload["tools"][0]["functionDeclarations"][1]["name"],
        "alpha"
    );

    let raw = std::str::from_utf8(&cap[0].1).expect("utf8");
    let pos_a = raw.find("\"a_key\"").expect("a_key");
    let pos_z = raw.find("\"z_key\"").expect("z_key");
    assert!(
        pos_a < pos_z,
        "JSON object keys must be lexicographically ordered"
    );

    server.abort();
}

#[tokio::test]
async fn gemini_parses_multichunk_cached_and_thoughts_tokens_into_usage() {
    let (base_url, _captured, server) = spawn_capture_server(|_, _| {
        ok_sse(concat!(
            "data: {\"modelVersion\":\"gemini-2.5-pro-001\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ponder\",\"thought\":true}]}}],\"usageMetadata\":{\"promptTokenCount\":500,\"cachedContentTokenCount\":320}}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"answer\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"candidatesTokenCount\":75,\"thoughtsTokenCount\":140}}\n\n"
        ))
    })
    .await;

    let plan = mk_plan(
        "sess-gem-usage",
        vec![CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "sys",
            vec![],
        )],
        vec![],
        vec![],
    );
    let client = GatewayClient::new(cfg_with_secret(
        "gem",
        format!("{base_url}/v1beta"),
        "gemini-2.5-pro",
        "gm-key",
    ))
    .expect("client");

    let resp = client
        .send_gemini_stream_cancellable(&mk_request(plan, "gemini-2.5-pro"), None, |_| {})
        .await
        .expect("ok");

    assert_eq!(resp.usage.total_input_tokens, Some(500));
    assert_eq!(resp.usage.cached_input_tokens, Some(320));
    assert_eq!(resp.usage.uncached_input_tokens, Some(180));
    assert_eq!(resp.usage.output_tokens, Some(75));
    assert_eq!(extract_reasoning_tokens(&resp.usage), Some(140));
    assert_eq!(resp.reasoning_content.as_deref(), Some("ponder"));
    assert_eq!(resp.output_text, "answer");

    server.abort();
}

#[tokio::test]
async fn gemini_malformed_usage_degrades_to_estimated_unavailable() {
    let (base_url, _captured, server) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":\"bad\",\"thoughtsTokenCount\":12}}\n\n")
    })
    .await;

    let plan = mk_plan("sess-gem-bad", vec![], vec![], vec![]);
    let client = GatewayClient::new(cfg_with_secret(
        "gem",
        format!("{base_url}/v1beta"),
        "gemini-2.5-pro",
        "gm-key",
    ))
    .expect("client");

    let resp = client
        .send_gemini_stream_cancellable(&mk_request(plan, "gemini-2.5-pro"), None, |_| {})
        .await
        .expect("ok");

    assert_eq!(resp.usage.provenance, UsageProvenance::EstimatedUnavailable);
    assert_eq!(resp.usage.total_input_tokens, None);
    assert_eq!(extract_reasoning_tokens(&resp.usage), None);

    server.abort();
}

// ---------------------------------------------------------------------------
// 4. ModelTierRouter: 4-tier dispatch, failover, post-delta ban, circuit breaker
// ---------------------------------------------------------------------------

#[tokio::test]
async fn router_dispatches_all_four_tiers_with_independent_reasoning_config() {
    let (url_oai, cap_oai, srv_oai) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"model\":\"m-oai\",\"choices\":[{\"delta\":{\"content\":\"oai\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;
    let (url_anth, cap_anth, srv_anth) = spawn_capture_server(|_, _| {
        ok_sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"plan\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
    })
    .await;
    let (url_gem, cap_gem, srv_gem) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"fast\"}]},\"finishReason\":\"STOP\"}]}\n\n")
    })
    .await;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Planner,
            vec![
                RouteTarget::new(
                    "planner-anth",
                    cfg_with_secret("anthropic", url_anth, "claude-opus-4-6", "sk-plan"),
                    WireProtocol::AnthropicMessages,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )
        .with_thinking_budget_tokens(4096),
        TierConfig::new(
            ModelTier::Executor,
            vec![
                RouteTarget::new(
                    "exec-oai",
                    cfg_with_secret("openai", url_oai.clone(), "gpt-5", "sk-exec"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )
        .with_reasoning_effort("medium"),
        TierConfig::new(
            ModelTier::Fast,
            vec![
                RouteTarget::new(
                    "fast-gem",
                    cfg_with_secret(
                        "gemini",
                        format!("{url_gem}/v1beta"),
                        "gemini-2.5-flash",
                        "sk-fast",
                    ),
                    WireProtocol::GeminiNative,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )
        .with_thinking_budget_tokens(512),
        TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fb-oai",
                    cfg_with_secret("openai-fb", url_oai, "gpt-5-mini", "sk-fb"),
                    WireProtocol::OpenAiResponses,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )
        .with_reasoning_effort("low"),
    ])
    .expect("router");

    let req = mk_request(mk_plan("sess-r", vec![], vec![], vec![]), "ignored");

    let r_plan = router
        .send_routed_stream(ModelTier::Planner, &req, None, |_| {})
        .await
        .expect("planner ok");
    assert_eq!(r_plan.receipt.requested_tier, ModelTier::Planner);
    assert_eq!(r_plan.receipt.resolved_tier, ModelTier::Planner);
    assert_eq!(r_plan.receipt.provider_id, "anthropic");
    assert_eq!(r_plan.receipt.thinking_budget_tokens, Some(4096));
    assert!(r_plan.receipt.failover_attempts.is_empty());

    let r_exec = router
        .send_routed_stream(ModelTier::Executor, &req, None, |_| {})
        .await
        .expect("executor ok");
    assert_eq!(r_exec.receipt.provider_id, "openai");
    assert_eq!(r_exec.receipt.reasoning_effort.as_deref(), Some("medium"));

    let r_fast = router
        .send_routed_stream(ModelTier::Fast, &req, None, |_| {})
        .await
        .expect("fast ok");
    assert_eq!(r_fast.receipt.provider_id, "gemini");
    assert_eq!(r_fast.receipt.thinking_budget_tokens, Some(512));

    let anth_payload: Value = serde_json::from_slice(&cap_anth.lock().unwrap()[0].1).unwrap();
    assert_eq!(anth_payload["thinking"]["budget_tokens"], 4096);
    let oai_payload: Value = serde_json::from_slice(&cap_oai.lock().unwrap()[0].1).unwrap();
    assert_eq!(oai_payload["reasoning_effort"], "medium");
    let gem_payload: Value = serde_json::from_slice(&cap_gem.lock().unwrap()[0].1).unwrap();
    assert_eq!(
        gem_payload["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        512
    );

    srv_oai.abort();
    srv_anth.abort();
    srv_gem.abort();
}

#[tokio::test]
async fn router_fails_over_pre_delta_429_and_503_across_providers_with_honest_receipt() {
    let (url_429, _cap_429, srv_429) =
        spawn_capture_server(|_, _| status_resp(429, "rate limited")).await;
    let (url_503, _cap_503, srv_503) =
        spawn_capture_server(|_, _| status_resp(503, "overloaded")).await;
    let (url_ok, _cap_ok, srv_ok) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"model\":\"backup-model\",\"choices\":[{\"delta\":{\"content\":\"saved\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Executor,
            vec![
                RouteTarget::new(
                    "exec-1",
                    cfg_with_secret("prov-a", url_429, "model-a", "sec-a"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
                RouteTarget::new(
                    "exec-2",
                    cfg_with_secret("prov-b", url_503, "model-b", "sec-b"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
        TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fb-1",
                    cfg_with_secret("prov-c", url_ok, "backup-model", "sec-c"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
    ])
    .expect("router");

    let req = mk_request(mk_plan("sess-fo", vec![], vec![], vec![]), "model-a");
    let routed = router
        .send_routed_stream(ModelTier::Executor, &req, None, |_| {})
        .await
        .expect("failover must succeed");

    assert_eq!(routed.response.output_text, "saved");
    assert_eq!(routed.receipt.requested_tier, ModelTier::Executor);
    assert_eq!(routed.receipt.resolved_tier, ModelTier::Fallback);
    assert_eq!(routed.receipt.route_id, "fb-1");
    assert_eq!(routed.receipt.provider_id, "prov-c");
    assert_eq!(routed.receipt.model_id, "backup-model");
    assert_eq!(routed.receipt.failover_attempts.len(), 2);
    assert_eq!(routed.receipt.failover_attempts[0].provider_id, "prov-a");
    assert!(!routed.receipt.failover_attempts[0].skipped_by_circuit_breaker);
    assert!(routed.receipt.failover_attempts[0].error.contains("429"));
    assert_eq!(routed.receipt.failover_attempts[1].provider_id, "prov-b");
    assert!(routed.receipt.failover_attempts[1].error.contains("503"));

    srv_429.abort();
    srv_503.abort();
    srv_ok.abort();
}

#[tokio::test]
async fn router_fails_over_pre_delta_timeout_to_fallback_tier() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let slow_addr: SocketAddr = listener.local_addr().expect("addr");
    let slow_srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });

    let (url_ok, _cap_ok, srv_ok) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"model\":\"fb-m\",\"choices\":[{\"delta\":{\"content\":\"timeout-recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;

    let mut slow_cfg = cfg_with_secret("slow-p", format!("http://{slow_addr}"), "slow-m", "sec");
    slow_cfg.timeout_ms = 60;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Planner,
            vec![
                RouteTarget::new("slow-route", slow_cfg, WireProtocol::OpenAiChat)
                    .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
        TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fb-route",
                    cfg_with_secret("fb-p", url_ok, "fb-m", "sec"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
    ])
    .expect("router");

    let req = mk_request(mk_plan("sess-to", vec![], vec![], vec![]), "slow-m");
    let routed = router
        .send_routed_stream(ModelTier::Planner, &req, None, |_| {})
        .await
        .expect("must recover on fallback");

    assert_eq!(routed.response.output_text, "timeout-recovered");
    assert_eq!(routed.receipt.resolved_tier, ModelTier::Fallback);
    assert_eq!(routed.receipt.failover_attempts.len(), 1);

    slow_srv.abort();
    srv_ok.abort();
}

#[tokio::test]
async fn router_forbids_fallback_switch_after_first_delta_emitted() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let drop_addr: SocketAddr = listener.local_addr().expect("addr");
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let p_hits = Arc::clone(&primary_hits);
    let drop_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            p_hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let chunk = "data: {\"model\":\"primary-m\",\"choices\":[{\"delta\":{\"content\":\"half-\"}}]}\n\n";
            let payload = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                chunk.len(),
                chunk
            );
            let _ = stream.write_all(payload.as_bytes()).await;
            let _ = stream.flush().await;
            drop(stream);
        }
    });

    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let fb_hits = Arc::clone(&fallback_hits);
    let (url_fb, _cap_fb, srv_fb) = spawn_capture_server(move |_, _| {
        fb_hits.fetch_add(1, Ordering::SeqCst);
        ok_sse("data: {\"model\":\"fb-m\",\"choices\":[{\"delta\":{\"content\":\"WRONG\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Executor,
            vec![
                RouteTarget::new(
                    "primary",
                    cfg_with_secret("p1", format!("http://{drop_addr}"), "primary-m", "sec"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
        TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fallback",
                    cfg_with_secret("p2", url_fb, "fb-m", "sec"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
    ])
    .expect("router");

    let req = mk_request(
        mk_plan("sess-no-splice", vec![], vec![], vec![]),
        "primary-m",
    );
    let mut seen = String::new();
    let err = router
        .send_routed_stream(ModelTier::Executor, &req, None, |ev| {
            if let OpenAiStreamDelta::Text(t) = ev {
                seen.push_str(t);
            }
        })
        .await
        .expect_err("post-delta drop must return error instead of switching models");

    assert!(matches!(err, GatewayError::Transport(_)));
    assert_eq!(seen, "half-");
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        fallback_hits.load(Ordering::SeqCst),
        0,
        "fallback MUST receive zero requests after primary emitted a delta"
    );

    drop_srv.abort();
    srv_fb.abort();
}

#[tokio::test]
async fn router_circuit_breaker_opens_skips_and_recovers_after_cooldown() {
    let primary_fail = Arc::new(AtomicUsize::new(1));
    let p_flag = Arc::clone(&primary_fail);
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let p_hits = Arc::clone(&primary_hits);

    let (url_primary, _cap_p, srv_p) = spawn_capture_server(move |_, _| {
        p_hits.fetch_add(1, Ordering::SeqCst);
        if p_flag.load(Ordering::SeqCst) == 1 {
            status_resp(503, "down")
        } else {
            ok_sse("data: {\"model\":\"p-m\",\"choices\":[{\"delta\":{\"content\":\"primary-back\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }
    })
    .await;

    let (url_fb, _cap_fb, srv_fb) = spawn_capture_server(|_, _| {
        ok_sse("data: {\"model\":\"fb-m\",\"choices\":[{\"delta\":{\"content\":\"from-fb\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Executor,
            vec![
                RouteTarget::new(
                    "primary",
                    cfg_with_secret("prov-p", url_primary, "p-m", "sec"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )
        .with_circuit_breaker(CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown: Duration::from_millis(80),
        }),
        TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fallback",
                    cfg_with_secret("prov-fb", url_fb, "fb-m", "sec"),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
    ])
    .expect("router");

    let req = mk_request(mk_plan("sess-cb", vec![], vec![], vec![]), "p-m");

    // Failures 1 and 2 trip the circuit breaker (threshold = 2).
    router
        .send_routed_stream(ModelTier::Executor, &req, None, |_| {})
        .await
        .expect("fb1");
    assert!(!router.circuit_state("primary").is_open);
    router
        .send_routed_stream(ModelTier::Executor, &req, None, |_| {})
        .await
        .expect("fb2");
    assert!(router.circuit_state("primary").is_open);
    assert_eq!(primary_hits.load(Ordering::SeqCst), 2);

    // Call 3 skips primary completely while circuit is open.
    let r3 = router
        .send_routed_stream(ModelTier::Executor, &req, None, |_| {})
        .await
        .expect("fb3");
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        2,
        "open circuit must skip primary"
    );
    assert!(r3.receipt.failover_attempts[0].skipped_by_circuit_breaker);

    // Recover primary and wait past cooldown window.
    primary_fail.store(0, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let r4 = router
        .send_routed_stream(ModelTier::Executor, &req, None, |_| {})
        .await
        .expect("recovered");
    assert_eq!(r4.response.output_text, "primary-back");
    assert_eq!(r4.receipt.route_id, "primary");
    assert_eq!(router.circuit_state("primary").consecutive_failures, 0);
    assert!(!router.circuit_state("primary").is_open);

    srv_p.abort();
    srv_fb.abort();
}

#[tokio::test]
async fn router_does_not_failover_on_non_retryable_4xx_or_cancel_and_redacts_secrets() {
    let secret = "super-secret-bearer-xyz-999";
    let (url_400, _cap_400, srv_400) = spawn_capture_server(|_, _| {
        status_resp(400, "bad request echoing super-secret-bearer-xyz-999")
    })
    .await;
    let fb_hits = Arc::new(AtomicUsize::new(0));
    let fb_h = Arc::clone(&fb_hits);
    let (url_fb, _cap_fb, srv_fb) = spawn_capture_server(move |_, _| {
        fb_h.fetch_add(1, Ordering::SeqCst);
        ok_sse("data: {\"model\":\"fb\",\"choices\":[{\"delta\":{\"content\":\"nope\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    })
    .await;

    let router = ModelTierRouter::new(vec![
        TierConfig::new(
            ModelTier::Executor,
            vec![
                RouteTarget::new(
                    "primary-400",
                    cfg_with_secret("prov-400", url_400, "m-400", secret),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
        TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fb",
                    cfg_with_secret("prov-fb", url_fb, "m-fb", secret),
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        ),
    ])
    .expect("router");

    // Debug output must never leak the bearer secret.
    let dbg = format!("{router:?}");
    assert!(!dbg.contains(secret), "router Debug leaked secret");

    // Non-retryable 400 must not failover and must redact secret from error body.
    let req = mk_request(mk_plan("sess-400", vec![], vec![], vec![]), "m-400");
    let err = router
        .send_routed_stream(ModelTier::Executor, &req, None, |_| {})
        .await
        .expect_err("400 must fail immediately");
    assert!(matches!(err, GatewayError::HttpStatus { status: 400, .. }));
    assert!(
        !err.to_string().contains(secret),
        "error body leaked secret"
    );
    assert_eq!(fb_hits.load(Ordering::SeqCst), 0);

    // Pre-cancelled token must abort immediately without hitting fallback.
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancel_err = router
        .send_routed_stream(ModelTier::Executor, &req, Some(&cancel), |_| {})
        .await
        .expect_err("cancelled must fail");
    assert!(matches!(cancel_err, GatewayError::Cancelled));
    assert_eq!(fb_hits.load(Ordering::SeqCst), 0);

    srv_400.abort();
    srv_fb.abort();
}

// ---------------------------------------------------------------------------
// 5. Append-Only Tools Prefix Stability (OpenAI / Responses / Anthropic / Gemini)
// ---------------------------------------------------------------------------

const CORE_NINE_TOOLS: &[&str] = &[
    "list_files",
    "read_file",
    "list_symbols",
    "glob_files",
    "search_text",
    "edit_file",
    "multi_replace",
    "run_command",
    "load_tools",
];

fn core_nine_schemas() -> Vec<ToolSchema> {
    CORE_NINE_TOOLS
        .iter()
        .map(|name| mk_tool(name, json!({"type": "object", "properties": {"b": {"type": "string"}, "a": {"type": "number"}}})))
        .collect()
}

fn extended_with_dup_schemas() -> Vec<ToolSchema> {
    let mut tools = core_nine_schemas();
    tools.push(mk_tool("lsp_diagnostics", json!({"type": "object"})));
    // Duplicate of an existing core tool must be deduplicated keeping the first occurrence.
    tools.push(mk_tool(
        "read_file",
        json!({"type": "object", "properties": {"dup": {"type": "boolean"}}}),
    ));
    tools.push(mk_tool("ask_user", json!({"type": "object"})));
    tools
}

fn expected_append_only_names() -> Vec<&'static str> {
    let mut names = CORE_NINE_TOOLS.to_vec();
    names.extend(["lsp_diagnostics", "ask_user"]);
    names
}

#[tokio::test]
async fn append_only_tools_prefix_bytes_identical_across_openai_chat_and_responses() {
    let (base_url, captured, server) = spawn_capture_server(|path, _| {
        if path.ends_with("/responses") {
            ok_sse("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"model\":\"gpt-5\"}}\n\n")
        } else {
            ok_sse("data: {\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }
    })
    .await;

    let sys = vec![CanonicalSegment::new(
        "s0",
        SegmentKind::System,
        TrustTier::User,
        true,
        "System",
        vec![],
    )];
    let plan_core = mk_plan("sess-ao-oai", sys.clone(), vec![], core_nine_schemas());
    let plan_ext = mk_plan("sess-ao-oai", sys, vec![], extended_with_dup_schemas());

    let client =
        GatewayClient::new(cfg_with_secret("oai", base_url, "gpt-5", "sk-test")).expect("client");

    // OpenAI Chat
    client
        .send_openai_chat_stream(&mk_request(plan_core.clone(), "gpt-5"), |_| {})
        .await
        .expect("chat core");
    client
        .send_openai_chat_stream(&mk_request(plan_ext.clone(), "gpt-5"), |_| {})
        .await
        .expect("chat ext");

    // OpenAI Responses
    client
        .send_openai_responses_stream_cancellable(&mk_request(plan_core, "gpt-5"), None, |_| {})
        .await
        .expect("resp core");
    client
        .send_openai_responses_stream_cancellable(&mk_request(plan_ext, "gpt-5"), None, |_| {})
        .await
        .expect("resp ext");

    let cap = captured.lock().expect("lock");
    assert_eq!(cap.len(), 4);

    // Chat checks
    let chat_c: Value = serde_json::from_slice(&cap[0].1).expect("json");
    let chat_e: Value = serde_json::from_slice(&cap[1].1).expect("json");
    let chat_c_arr = chat_c["tools"].as_array().expect("chat core tools");
    let chat_e_arr = chat_e["tools"].as_array().expect("chat ext tools");
    let chat_names: Vec<&str> = chat_e_arr
        .iter()
        .map(|t| t["function"]["name"].as_str().expect("name"))
        .collect();
    assert_eq!(chat_names, expected_append_only_names());
    assert_eq!(
        serde_json::to_vec(chat_c_arr).expect("ser"),
        serde_json::to_vec(&chat_e_arr[..9]).expect("ser"),
        "OpenAI Chat tools[0..9] bytes must be 100% identical after load_tools"
    );

    // Responses checks
    let resp_c: Value = serde_json::from_slice(&cap[2].1).expect("json");
    let resp_e: Value = serde_json::from_slice(&cap[3].1).expect("json");
    let resp_c_arr = resp_c["tools"].as_array().expect("resp core tools");
    let resp_e_arr = resp_e["tools"].as_array().expect("resp ext tools");
    let resp_names: Vec<&str> = resp_e_arr
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert_eq!(resp_names, expected_append_only_names());
    assert_eq!(
        serde_json::to_vec(resp_c_arr).expect("ser"),
        serde_json::to_vec(&resp_e_arr[..9]).expect("ser"),
        "OpenAI Responses tools[0..9] bytes must be 100% identical after load_tools"
    );

    server.abort();
}

#[tokio::test]
async fn append_only_tools_prefix_bytes_identical_on_anthropic_and_gemini() {
    let (base_url, captured, server) = spawn_capture_server(|path, _| {
        if path.contains("messages") {
            ok_sse("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
        } else {
            ok_sse("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n")
        }
    })
    .await;

    let sys = vec![
        CanonicalSegment::new(
            "s0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "System",
            vec![],
        ),
        CanonicalSegment::new(
            "u1",
            SegmentKind::UserMessage,
            TrustTier::User,
            true,
            "hello",
            vec![],
        ),
    ];
    let plan_core = mk_plan("sess-ao-ag", sys.clone(), vec![], core_nine_schemas());
    let plan_ext = mk_plan("sess-ao-ag", sys, vec![], extended_with_dup_schemas());

    let anth_client = GatewayClient::new(cfg_with_secret(
        "anth",
        base_url.clone(),
        "claude-sonnet-4-5",
        "sk-ant",
    ))
    .expect("anth client");
    anth_client
        .send_anthropic_messages_stream(&mk_request(plan_core.clone(), "claude-sonnet-4-5"), |_| {})
        .await
        .expect("anth core");
    anth_client
        .send_anthropic_messages_stream(&mk_request(plan_ext.clone(), "claude-sonnet-4-5"), |_| {})
        .await
        .expect("anth ext");

    let gem_client = GatewayClient::new(cfg_with_secret(
        "gem",
        format!("{base_url}/v1beta"),
        "gemini-2.5-pro",
        "gm-key",
    ))
    .expect("gem client");
    gem_client
        .send_gemini_stream_cancellable(&mk_request(plan_core, "gemini-2.5-pro"), None, |_| {})
        .await
        .expect("gem core");
    gem_client
        .send_gemini_stream_cancellable(&mk_request(plan_ext, "gemini-2.5-pro"), None, |_| {})
        .await
        .expect("gem ext");

    let cap = captured.lock().expect("lock");
    assert_eq!(cap.len(), 4);

    // Anthropic checks
    let anth_c: Value = serde_json::from_slice(&cap[0].1).expect("json");
    let anth_e: Value = serde_json::from_slice(&cap[1].1).expect("json");
    let anth_c_arr = anth_c["tools"].as_array().expect("anth core tools");
    let anth_e_arr = anth_e["tools"].as_array().expect("anth ext tools");
    let anth_names: Vec<&str> = anth_e_arr
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert_eq!(anth_names, expected_append_only_names());
    assert_eq!(anth_e_arr[8]["name"], "load_tools");
    assert_eq!(anth_e_arr[8]["cache_control"]["type"], "ephemeral");
    assert_eq!(anth_e_arr[10]["cache_control"]["type"], "ephemeral");
    assert!(count_all_cache_control(&anth_e) <= 4);
    assert_eq!(
        serde_json::to_vec(anth_c_arr).expect("ser"),
        serde_json::to_vec(&anth_e_arr[..9]).expect("ser"),
        "Anthropic tools[0..9] bytes (including load_tools cache_control) must be 100% identical after load_tools"
    );

    // Gemini checks
    let gem_c: Value = serde_json::from_slice(&cap[2].1).expect("json");
    let gem_e: Value = serde_json::from_slice(&cap[3].1).expect("json");
    let gem_c_arr = gem_c["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("gem core decls");
    let gem_e_arr = gem_e["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("gem ext decls");
    let gem_names: Vec<&str> = gem_e_arr
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert_eq!(gem_names, expected_append_only_names());
    assert_eq!(
        serde_json::to_vec(gem_c_arr).expect("ser"),
        serde_json::to_vec(&gem_e_arr[..9]).expect("ser"),
        "Gemini functionDeclarations[0..9] bytes must be 100% identical after load_tools"
    );

    server.abort();
}
