use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_protocol::{
    CanonicalSegment, GatewayRequest, PromptPlan, ProtocolVersion, SegmentKind, SessionMode,
    TrustTier, UsageProvenance, sha256_hex,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::proxy::{
    ProxyEndpoint, connect_http_tunnel, glob_matches, is_loopback_host, no_proxy_matches,
    parse_proxy_value, parse_windows_reg_proxy,
};
use crate::transport::{GatewayClient, RetryPolicy, is_retryable_error};
use crate::{GatewayConfig, GatewayError, ProviderAuth, build_rustls_client_config};

#[test]
fn transient_tls_errors_are_retryable_but_cert_errors_are_not() {
    for msg in [
        "TLS handshake failed: tls handshake eof",
        "TLS handshake failed: unexpected eof",
        "TLS handshake failed: connection reset by peer",
        "TLS handshake failed: broken pipe",
        "TLS handshake failed: timed out",
        "TLS handshake failed: peer closed connection without sending TLS close_notify",
    ] {
        assert!(
            is_retryable_error(&GatewayError::Tls(msg.to_string())),
            "expected retryable TLS error: {msg}"
        );
    }

    for msg in [
        "invalid peer certificate: UnknownIssuer",
        "invalid TLS server name 'bad host'",
        "TLS protocol version config failed: nope",
        "failed to load any root certificates from webpki-root-certs",
        "bad certificate",
        "certificate expired",
        "NotValidForName",
    ] {
        assert!(
            !is_retryable_error(&GatewayError::Tls(msg.to_string())),
            "expected non-retryable TLS error: {msg}"
        );
    }
}

#[test]
fn rustls_client_config_advertises_http1_alpn() {
    let cfg = build_rustls_client_config().expect("build rustls client config");
    assert_eq!(cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);
}

#[test]
fn proxy_parser_handles_env_windows_and_no_proxy_rules() {
    assert!(is_loopback_host("localhost"));
    assert!(is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("::1"));
    assert!(is_loopback_host("[::1]"));
    assert!(is_loopback_host("0.0.0.0"));
    assert!(is_loopback_host("api.localhost"));
    assert!(!is_loopback_host("api.thatgfsj.xyz"));

    assert!(no_proxy_matches("api.example.com", 443, "*"));
    assert!(no_proxy_matches("api.example.com", 443, ".example.com"));
    assert!(no_proxy_matches("example.com", 443, ".example.com"));
    assert!(no_proxy_matches(
        "api.example.com",
        8443,
        "example.com:8443"
    ));
    assert!(!no_proxy_matches(
        "api.example.com",
        443,
        "example.com:8443"
    ));
    assert!(!no_proxy_matches("api.other.com", 443, "example.com"));

    assert!(glob_matches("*zhihu.com", "www.zhihu.com"));
    assert!(glob_matches("203.0.113.*", "203.0.113.2"));
    assert!(!glob_matches("203.0.113.*", "198.51.100.1"));

    let win = parse_proxy_value("http=127.0.0.1:7890;https=127.0.0.1:7891", "https")
        .expect("parse windows https proxy");
    assert_eq!(win.host, "127.0.0.1");
    assert_eq!(win.port, 7891);
    assert_eq!(win.basic_auth, None);

    let auth = parse_proxy_value("http://alice:s3cr3t@proxy.local:8088", "https")
        .expect("parse authenticated proxy");
    assert_eq!(auth.host, "proxy.local");
    assert_eq!(auth.port, 8088);
    assert_eq!(auth.basic_auth.as_deref(), Some("alice:s3cr3t"));

    assert!(parse_proxy_value("socks5://127.0.0.1:1080", "https").is_none());

    let reg_disabled =
        "\n    ProxyEnable    REG_DWORD    0x0\n    ProxyServer    REG_SZ    127.0.0.1:7890\n";
    assert!(parse_windows_reg_proxy(reg_disabled).is_none());

    let reg_enabled = "\n    ProxyEnable    REG_DWORD    0x1\n    ProxyServer    REG_SZ    127.0.0.1:7890\n    ProxyOverride    REG_SZ    localhost;<local>\n";
    let parsed = parse_windows_reg_proxy(reg_enabled).expect("enabled windows proxy");
    assert_eq!(parsed.proxy_server, "127.0.0.1:7890");
    assert_eq!(parsed.proxy_override.as_deref(), Some("localhost;<local>"));
}

#[tokio::test]
async fn http_connect_tunnel_succeeds_and_rejects_non_200_without_leaking_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // First connection: expect CONNECT + Basic auth, reply 200 and echo 4 bytes.
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 512];
        let n = sock.read(&mut buf).await.unwrap();
        let req_text = String::from_utf8_lossy(&buf[..n]);
        assert!(req_text.starts_with("CONNECT api.example.com:443 HTTP/1.1\r\n"));
        assert!(req_text.contains("Proxy-Authorization: Basic "));
        sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let mut ping = [0u8; 4];
        sock.read_exact(&mut ping).await.unwrap();
        assert_eq!(&ping, b"PING");
        sock.write_all(b"PONG").await.unwrap();

        // Second connection: reject with 407.
        let (mut sock2, _) = listener.accept().await.unwrap();
        let _ = sock2.read(&mut buf).await.unwrap();
        sock2
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
            .await
            .unwrap();
    });

    let proxy = ProxyEndpoint {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        basic_auth: Some("user:super-secret-pw".to_string()),
    };
    let mut stream = connect_http_tunnel(&proxy, "api.example.com", 443)
        .await
        .expect("CONNECT tunnel should succeed");
    stream.write_all(b"PING").await.unwrap();
    let mut pong = [0u8; 4];
    stream.read_exact(&mut pong).await.unwrap();
    assert_eq!(&pong, b"PONG");
    drop(stream);

    let err = connect_http_tunnel(&proxy, "api.example.com", 443)
        .await
        .expect_err("407 must fail");
    let err_msg = err.to_string();
    assert!(err_msg.contains("407"), "expected 407 in error: {err_msg}");
    assert!(
        !err_msg.contains("super-secret-pw"),
        "proxy error must never leak credentials: {err_msg}"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn keep_alive_pool_reuses_single_tcp_connection_across_two_openai_turns() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_srv = Arc::clone(&accepted);

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        accepted_srv.fetch_add(1, Ordering::SeqCst);
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{sse}",
            sse.len()
        );
        for _ in 0..2 {
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            loop {
                let n = sock.read(&mut b).await.unwrap();
                if n == 0 {
                    return;
                }
                head.push(b[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&head);
            let content_len: usize = head_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            if content_len > 0 {
                let mut body = vec![0u8; content_len];
                sock.read_exact(&mut body).await.unwrap();
            }
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        }
    });

    let cfg = GatewayConfig {
        provider_id: "mock".to_string(),
        endpoint_url: format!("http://127.0.0.1:{}/v1", addr.port()),
        default_model: "m".to_string(),
        timeout_ms: 5_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
        auth: ProviderAuth::None,
    };
    let client = GatewayClient::new(cfg)
        .unwrap()
        .with_retry_policy(RetryPolicy::disabled());
    let make_req = || {
        let seg = CanonicalSegment::new(
            "sys",
            SegmentKind::System,
            TrustTier::User,
            true,
            "hi",
            vec![],
        );
        let hash = sha256_hex(seg.content.as_bytes());
        GatewayRequest {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            model: "m".to_string(),
            plan: PromptPlan {
                plan_id: Uuid::new_v4(),
                session_id: "sess-ka".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "m".to_string(),
                provider_id: "mock".to_string(),
                stable_prefix_segments: vec![seg],
                dynamic_suffix_segments: vec![],
                active_tools: vec![],
                prefix_bytes: 2,
                prefix_sha256: hash.clone(),
                plan_fingerprint: hash,
                compile_duration_us: 1,
                reused_from_plan_id: None,
            },
            stream: true,
            max_output_tokens: Some(64),
            temperature: None,
            reasoning_effort: None,
            thinking_budget_tokens: None,
        }
    };

    let r1 = client
        .clone()
        .send_openai_chat_stream(&make_req(), |_| {})
        .await
        .expect("first turn succeeds");
    assert_eq!(r1.output_text, "ok");

    let r2 = client
        .clone()
        .send_openai_chat_stream(&make_req(), |_| {})
        .await
        .expect("second turn reuses keep-alive connection");
    assert_eq!(r2.output_text, "ok");

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "expected both requests to reuse a single TCP connection"
    );
    server.await.unwrap();
}
