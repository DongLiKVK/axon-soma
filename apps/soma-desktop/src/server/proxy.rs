use std::time::Duration;

use http::header::{ACCEPT, CACHE_CONTROL, CONTENT_TYPE, HOST, LOCATION};
use http::{HeaderName, Method, Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Bytes, Incoming};
use hyper::client::conn::http1 as client_http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use url::Url;

use crate::DesktopError;
use crate::security::{apply_security_headers, max_body_bytes_for_path};

use super::{DesktopBody, error_response, fallback_internal_error, read_body_with_limit};

const UPSTREAM_CONNECT_TIMEOUT_MS: u64 = 10_000;
const UPSTREAM_BODY_TIMEOUT_MS: u64 = 90_000;
const UPSTREAM_JSON_TIMEOUT_MS: u64 = 1_200;
const PROXY_SSE_CHANNEL_CAPACITY: usize = 256;
const PROXY_SSE_SEND_TIMEOUT_SECS: u64 = 30;
const LAST_EVENT_ID_HEADER: HeaderName = HeaderName::from_static("last-event-id");
const MAX_FORWARD_HEADER_LEN: usize = 256;
const MAX_UPSTREAM_BODY_BYTES: usize = 32 * 1024 * 1024;

fn format_host_header(host: &str, port: u16) -> String {
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn read_upstream_body_with_limit(
    mut body: Incoming,
    max_bytes: usize,
) -> Result<Bytes, DesktopError> {
    if body.size_hint().lower() > max_bytes as u64 {
        return Err(DesktopError::Upstream(format!(
            "upstream response body exceeds limit of {max_bytes} bytes"
        )));
    }
    let mut buf = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res
            .map_err(|err| DesktopError::Upstream(format!("read upstream body: {err}")))?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > max_bytes {
                return Err(DesktopError::Upstream(format!(
                    "upstream response body exceeds limit of {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(buf))
}

fn is_safe_forward_header(val: &http::HeaderValue, require_non_empty: bool) -> bool {
    let Ok(raw) = val.to_str() else {
        return false;
    };
    if raw.len() > MAX_FORWARD_HEADER_LEN || raw.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
    {
        return false;
    }
    !require_non_empty || !raw.trim().is_empty()
}

pub(super) async fn fetch_upstream_json(base_url: &Url, path: &str) -> Option<serde_json::Value> {
    let host = base_url.host_str()?.trim_matches(['[', ']']);
    let port = base_url.port_or_known_default().unwrap_or(80);
    let host_header = format_host_header(host, port);
    let stream = timeout(
        Duration::from_millis(UPSTREAM_JSON_TIMEOUT_MS),
        TcpStream::connect((host, port)),
    )
    .await
    .ok()?
    .ok()?;
    let io = TokioIo::new(stream);
    let (mut sender, conn) = client_http1::handshake(io).await.ok()?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(HOST, &host_header)
        .header(ACCEPT, "application/json")
        .body(Full::new(Bytes::new()))
        .ok()?;
    let resp = timeout(
        Duration::from_millis(UPSTREAM_JSON_TIMEOUT_MS),
        sender.send_request(req),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = timeout(
        Duration::from_millis(UPSTREAM_JSON_TIMEOUT_MS),
        read_upstream_body_with_limit(resp.into_body(), MAX_UPSTREAM_BODY_BYTES),
    )
    .await
    .ok()?
    .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(super) async fn post_upstream_json(
    base_url: &Url,
    path: &str,
    payload: &serde_json::Value,
    timeout_ms: u64,
) -> Result<(http::StatusCode, Bytes), DesktopError> {
    let host = base_url
        .host_str()
        .map(|h| h.trim_matches(['[', ']']))
        .ok_or_else(|| DesktopError::InvalidUrl("attached bridge_url missing host".to_string()))?;
    let port = base_url.port_or_known_default().unwrap_or(80);
    let host_header = format_host_header(host, port);
    let body_bytes = serde_json::to_vec(payload)
        .map_err(|err| DesktopError::InvalidRequest(format!("encode upstream json: {err}")))?;

    let stream = timeout(
        Duration::from_millis(timeout_ms.min(UPSTREAM_CONNECT_TIMEOUT_MS)),
        TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| DesktopError::Upstream(format!("connect timed out to {host_header}")))?
    .map_err(|err| DesktopError::Upstream(format!("connect failed to {host_header}: {err}")))?;

    let io = TokioIo::new(stream);
    let (mut sender, conn) = client_http1::handshake(io)
        .await
        .map_err(|err| DesktopError::Upstream(format!("handshake failed: {err}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(HOST, &host_header)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .body(Full::new(Bytes::from(body_bytes)))
        .map_err(|err| DesktopError::InvalidRequest(err.to_string()))?;

    let resp = timeout(Duration::from_millis(timeout_ms), sender.send_request(req))
        .await
        .map_err(|_| DesktopError::Upstream("upstream response timeout".to_string()))?
        .map_err(|err| DesktopError::Upstream(format!("upstream request error: {err}")))?;

    let status = resp.status();
    let bytes = timeout(
        Duration::from_millis(timeout_ms),
        read_upstream_body_with_limit(resp.into_body(), MAX_UPSTREAM_BODY_BYTES),
    )
    .await
    .map_err(|_| DesktopError::Upstream("upstream body timeout".to_string()))??;
    Ok((status, bytes))
}

pub(super) async fn proxy_to_bridge(
    base_url: &Url,
    req: Request<Incoming>,
    path_override: Option<&str>,
) -> Response<DesktopBody> {
    let method = req.method().clone();
    let path_and_query = match path_override {
        Some(override_path) => match req.uri().query() {
            Some(q) => format!("{override_path}?{q}"),
            None => override_path.to_string(),
        },
        None => req
            .uri()
            .path_and_query()
            .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string()),
    };
    let effective_path = path_override
        .unwrap_or_else(|| req.uri().path())
        .to_string();
    let req_content_type = req.headers().get(CONTENT_TYPE).cloned();
    let req_accept = req.headers().get(ACCEPT).cloned();
    let req_last_event_id = req
        .headers()
        .get(&LAST_EVENT_ID_HEADER)
        .filter(|v| is_safe_forward_header(v, true))
        .cloned();
    let req_cache_control = req
        .headers()
        .get(CACHE_CONTROL)
        .filter(|v| is_safe_forward_header(v, false))
        .cloned();
    let is_sse_path = effective_path.ends_with("/events");
    let max_body = max_body_bytes_for_path(&effective_path);

    let body_bytes = match read_body_with_limit(req.into_body(), max_body).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };

    let host = match base_url.host_str() {
        Some(h) => h.trim_matches(['[', ']']),
        None => {
            return error_response(DesktopError::InvalidUrl(
                "attached bridge_url missing host".to_string(),
            ));
        }
    };
    let port = base_url.port_or_known_default().unwrap_or(80);
    let host_header = format_host_header(host, port);

    let stream = match timeout(
        Duration::from_millis(UPSTREAM_CONNECT_TIMEOUT_MS),
        TcpStream::connect((host, port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            return error_response(DesktopError::Upstream(format!(
                "connect failed to {host_header}: {err}"
            )));
        }
        Err(_) => {
            return error_response(DesktopError::Upstream(format!(
                "connect timed out to {host_header}"
            )));
        }
    };

    let io = TokioIo::new(stream);
    let (mut sender, conn) = match client_http1::handshake(io).await {
        Ok(pair) => pair,
        Err(err) => {
            return error_response(DesktopError::Upstream(format!("handshake failed: {err}")));
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(&path_and_query)
        .header(HOST, &host_header);
    if let Some(ct) = req_content_type {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    if let Some(ac) = req_accept {
        builder = builder.header(ACCEPT, ac);
    }
    if let Some(last_id) = req_last_event_id {
        builder = builder.header(LAST_EVENT_ID_HEADER, last_id);
    }
    if let Some(cc) = req_cache_control {
        builder = builder.header(CACHE_CONTROL, cc);
    }
    let upstream_req = match builder.body(Full::new(body_bytes)) {
        Ok(r) => r,
        Err(err) => return error_response(DesktopError::InvalidRequest(err.to_string())),
    };

    let resp = match timeout(
        Duration::from_millis(UPSTREAM_CONNECT_TIMEOUT_MS),
        sender.send_request(upstream_req),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            return error_response(DesktopError::Upstream(format!(
                "upstream request error: {err}"
            )));
        }
        Err(_) => {
            return error_response(DesktopError::Upstream(
                "upstream response header timeout".to_string(),
            ));
        }
    };

    let status = resp.status();
    let redirect_location = status
        .is_redirection()
        .then(|| resp.headers().get(LOCATION).cloned())
        .flatten();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let content_type_lower = content_type.to_ascii_lowercase();
    let is_sse = status.is_success()
        && (content_type_lower.contains("text/event-stream")
            || (is_sse_path && !content_type_lower.contains("application/json")));

    if is_sse {
        let mut body = resp.into_body();
        let (tx, rx) = mpsc::channel::<Bytes>(PROXY_SSE_CHANNEL_CAPACITY);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = tx.closed() => break,
                    frame_opt = body.frame() => {
                        let Some(frame_res) = frame_opt else {
                            break;
                        };
                        match frame_res {
                            Ok(frame) => {
                                if let Ok(data) = frame.into_data() {
                                    match timeout(
                                        Duration::from_secs(PROXY_SSE_SEND_TIMEOUT_SECS),
                                        tx.send(data),
                                    )
                                    .await
                                    {
                                        Ok(Ok(())) => {}
                                        Ok(Err(_)) | Err(_) => break,
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        return match Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "text/event-stream")
            .header(CACHE_CONTROL, "no-store")
            .body(DesktopBody::bounded_sse(rx))
        {
            Ok(mut out) => {
                apply_security_headers(out.headers_mut(), None);
                out
            }
            Err(_) => fallback_internal_error(),
        };
    }

    let bytes = match timeout(
        Duration::from_millis(UPSTREAM_BODY_TIMEOUT_MS),
        read_upstream_body_with_limit(resp.into_body(), MAX_UPSTREAM_BODY_BYTES),
    )
    .await
    {
        Ok(Ok(collected)) => collected,
        Ok(Err(err)) => return error_response(err),
        Err(_) => {
            return error_response(DesktopError::Upstream("upstream body timeout".to_string()));
        }
    };

    let mut out_builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type);
    if let Some(loc) = redirect_location {
        out_builder = out_builder.header(LOCATION, loc);
    }
    match out_builder.body(DesktopBody::single_body(bytes)) {
        Ok(mut out) => {
            apply_security_headers(out.headers_mut(), None);
            out
        }
        Err(_) => fallback_internal_error(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_host_header_brackets_ipv6_literals() {
        assert_eq!(format_host_header("::1", 8080), "[::1]:8080");
        assert_eq!(format_host_header("[::1]", 8080), "[::1]:8080");
        assert_eq!(format_host_header("127.0.0.1", 8080), "127.0.0.1:8080");
    }
}
