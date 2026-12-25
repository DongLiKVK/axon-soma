#![forbid(unsafe_code)]

//! Offline loopback integration test harness for the `axon-client-foundation` stack.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use axon_protocol::{
    GatewayRequest, GatewayResponse, GatewayStreamEvent, ProtocolVersion, ProviderCapabilities,
    ProviderUsageReceipt, ToolCallRequest, UsageProvenance,
};
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const PROTOCOL_VERSION_HEADER: &str = "x-axon-protocol-version";

/// Configurable state served by [`MockProviderServer`] on loopback `127.0.0.1:0`.
#[derive(Debug)]
pub struct MockServerState {
    pub capabilities: ProviderCapabilities,
    pub stream_events: Vec<GatewayStreamEvent>,
    pub completion_text: String,
    pub tool_calls: Vec<ToolCallRequest>,
    pub hit_count: AtomicUsize,
}

impl Default for MockServerState {
    fn default() -> Self {
        Self {
            capabilities: ProviderCapabilities::default(),
            stream_events: Vec::new(),
            completion_text: "mock completion response".to_string(),
            tool_calls: Vec::new(),
            hit_count: AtomicUsize::new(0),
        }
    }
}

/// Offline loopback HTTP/1.1 mock provider server for end-to-end integration tests.
///
/// Always stamps unary completion receipts with [`UsageProvenance::SimulatedMockServer`]
/// and aborts its background accept loop when dropped.
#[derive(Debug)]
pub struct MockProviderServer {
    addr: SocketAddr,
    state: Arc<MockServerState>,
    task: JoinHandle<()>,
}

impl MockProviderServer {
    /// Binds `127.0.0.1:0` and starts serving mock completion, SSE stream, and capability routes.
    pub async fn start(state: MockServerState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback mock server");
        let addr = listener.local_addr().expect("mock server local_addr");
        let state = Arc::new(state);
        let server_state = Arc::clone(&state);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_state = Arc::clone(&server_state);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let req_state = Arc::clone(&conn_state);
                        async move { Ok::<_, Infallible>(handle_request(req, req_state).await) }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        Self { addr, state, task }
    }

    /// Returns the `http://127.0.0.1:<port>` base URL for [`axon_gateway::GatewayConfig`].
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Returns the total number of HTTP requests handled by this server.
    #[must_use]
    pub fn hit_count(&self) -> usize {
        self.state.hit_count.load(Ordering::SeqCst)
    }
}

impl Drop for MockProviderServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ChunkedBody {
    chunks: VecDeque<Bytes>,
}

impl ChunkedBody {
    fn from_single(bytes: Bytes) -> Self {
        let mut chunks = VecDeque::with_capacity(1);
        chunks.push_back(bytes);
        Self { chunks }
    }

    fn from_chunks(chunks: Vec<Bytes>) -> Self {
        Self {
            chunks: VecDeque::from(chunks),
        }
    }
}

impl Body for ChunkedBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.chunks.pop_front() {
            Some(chunk) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            None => Poll::Ready(None),
        }
    }
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<MockServerState>,
) -> Response<ChunkedBody> {
    state.hit_count.fetch_add(1, Ordering::SeqCst);

    let echoed_version = req
        .headers()
        .get(PROTOCOL_VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| ProtocolVersion::CURRENT.to_string());

    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match (method, path.as_str()) {
        (Method::POST, "/v1/completions") => handle_completions(req, &state, &echoed_version).await,
        (Method::POST, "/v1/stream") => handle_stream(req, &state, &echoed_version).await,
        (Method::GET, "/v1/capabilities") => handle_capabilities(&state, &echoed_version),
        _ => text_response(StatusCode::NOT_FOUND, "not found", &echoed_version),
    }
}

async fn handle_completions(
    req: Request<Incoming>,
    state: &MockServerState,
    echoed_version: &str,
) -> Response<ChunkedBody> {
    let body_bytes = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            return text_response(
                StatusCode::BAD_REQUEST,
                &format!("failed to read request body: {err}"),
                echoed_version,
            );
        }
    };

    let parsed: GatewayRequest = match serde_json::from_slice(&body_bytes) {
        Ok(req) => req,
        Err(err) => {
            return text_response(
                StatusCode::BAD_REQUEST,
                &format!("invalid GatewayRequest JSON: {err}"),
                echoed_version,
            );
        }
    };

    let finish_reason = if state.tool_calls.is_empty() {
        Some("stop".to_string())
    } else {
        Some("tool_calls".to_string())
    };

    let resp = GatewayResponse {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: parsed.request_id,
        model: parsed.model,
        output_text: state.completion_text.clone(),
        reasoning_content: None,
        tool_calls: state.tool_calls.clone(),
        usage: ProviderUsageReceipt {
            total_input_tokens: Some(120),
            cached_input_tokens: Some(80),
            uncached_input_tokens: Some(40),
            cache_creation_input_tokens: None,
            output_tokens: Some(24),
            provenance: UsageProvenance::SimulatedMockServer,
            raw_source: Some("loopback-mock-server".to_string()),
        },
        finish_reason,
    };

    json_response(StatusCode::OK, &resp, echoed_version)
}

async fn handle_stream(
    req: Request<Incoming>,
    state: &MockServerState,
    echoed_version: &str,
) -> Response<ChunkedBody> {
    if let Err(err) = req.into_body().collect().await {
        return text_response(
            StatusCode::BAD_REQUEST,
            &format!("failed to read stream request body: {err}"),
            echoed_version,
        );
    }

    let mut chunks = Vec::new();
    for event in &state.stream_events {
        let json = match serde_json::to_string(event) {
            Ok(encoded) => encoded,
            Err(err) => {
                return text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("failed to serialize stream event: {err}"),
                    echoed_version,
                );
            }
        };
        let frame = format!("event: message\ndata: {json}\n\n");
        let raw = frame.as_bytes();
        let split_at = raw.len() / 2;
        if split_at > 0 {
            chunks.push(Bytes::copy_from_slice(&raw[..split_at]));
            chunks.push(Bytes::copy_from_slice(&raw[split_at..]));
        } else {
            chunks.push(Bytes::copy_from_slice(raw));
        }
    }
    chunks.push(Bytes::from_static(b"data: [DONE]\n\n"));

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream");
    if let Ok(val) = HeaderValue::from_str(echoed_version) {
        builder = builder.header(HeaderName::from_static(PROTOCOL_VERSION_HEADER), val);
    }
    builder
        .body(ChunkedBody::from_chunks(chunks))
        .expect("build SSE response")
}

fn handle_capabilities(state: &MockServerState, echoed_version: &str) -> Response<ChunkedBody> {
    json_response(StatusCode::OK, &state.capabilities, echoed_version)
}

fn json_response<T: serde::Serialize>(
    status: StatusCode,
    payload: &T,
    echoed_version: &str,
) -> Response<ChunkedBody> {
    let bytes = serde_json::to_vec(payload).expect("serialize JSON response");
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json");
    if let Ok(val) = HeaderValue::from_str(echoed_version) {
        builder = builder.header(HeaderName::from_static(PROTOCOL_VERSION_HEADER), val);
    }
    builder
        .body(ChunkedBody::from_single(Bytes::from(bytes)))
        .expect("build JSON response")
}

fn text_response(status: StatusCode, body: &str, echoed_version: &str) -> Response<ChunkedBody> {
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8");
    if let Ok(val) = HeaderValue::from_str(echoed_version) {
        builder = builder.header(HeaderName::from_static(PROTOCOL_VERSION_HEADER), val);
    }
    builder
        .body(ChunkedBody::from_single(Bytes::from(
            body.as_bytes().to_vec(),
        )))
        .expect("build text response")
}
