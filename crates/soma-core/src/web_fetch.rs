//! Controlled read-only web fetch with SSRF protection for Harness v3.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axon_gateway::build_rustls_client_config;
use axon_gateway::rustls::pki_types::ServerName;
use axon_gateway::tokio_rustls::TlsConnector;
use http::header::{ACCEPT, CONTENT_TYPE, HOST, USER_AGENT};
use http::{Method, Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::time::timeout;
use url::{Host, Url};

use crate::SomaError;

/// Maximum number of response body bytes read by [`fetch_url_text`].
pub const MAX_WEB_FETCH_BYTES: usize = 256 * 1024;

/// Default request timeout for [`fetch_url_text`] in milliseconds.
pub const DEFAULT_WEB_FETCH_TIMEOUT_MS: u64 = 15_000;

const MIN_WEB_FETCH_TIMEOUT_MS: u64 = 100;
const MAX_WEB_FETCH_TIMEOUT_MS: u64 = 60_000;

/// Result returned by [`fetch_url_text`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebFetchResult {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub text: String,
    pub truncated: bool,
    pub bytes_read: usize,
}

/// Fetches a URL over HTTP/HTTPS with SSRF protections, bounded response reading,
/// and HTML-to-text cleaning.
pub async fn fetch_url_text(
    url: &str,
    max_bytes: usize,
    timeout_ms: u64,
) -> Result<WebFetchResult, SomaError> {
    fetch_url_text_with_options(url, max_bytes, timeout_ms, false).await
}

pub(crate) async fn fetch_url_text_with_options(
    url: &str,
    max_bytes: usize,
    timeout_ms: u64,
    allow_loopback_for_test: bool,
) -> Result<WebFetchResult, SomaError> {
    let parsed = Url::parse(url.trim())
        .map_err(|err| SomaError::InvalidRequest(format!("invalid fetch URL: {err}")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(SomaError::InvalidRequest(format!(
            "unsupported URL scheme '{}'; only http and https are allowed",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SomaError::InvalidRequest(
            "URL userinfo is forbidden".to_string(),
        ));
    }

    let raw_host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| SomaError::InvalidRequest("URL missing host".to_string()))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| SomaError::InvalidRequest("URL missing port".to_string()))?;

    let bare_host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let host_lower = bare_host.trim_end_matches('.').to_ascii_lowercase();
    if !allow_loopback_for_test
        && (host_lower == "localhost" || host_lower.ends_with(".localhost"))
    {
        return Err(SomaError::InvalidRequest(format!(
            "SSRF protection blocked host '{raw_host}'"
        )));
    }

    // Validate literal IP hosts before any DNS lookup.
    match parsed.host() {
        Some(Host::Ipv4(ip)) => {
            if is_blocked_ip(IpAddr::V4(ip), allow_loopback_for_test) {
                return Err(SomaError::InvalidRequest(format!(
                    "SSRF protection blocked IP address '{ip}'"
                )));
            }
        }
        Some(Host::Ipv6(ip)) => {
            if is_blocked_ip(IpAddr::V6(ip), allow_loopback_for_test) {
                return Err(SomaError::InvalidRequest(format!(
                    "SSRF protection blocked IP address '{ip}'"
                )));
            }
        }
        Some(Host::Domain(domain)) => {
            if let Ok(ip) = domain.parse::<IpAddr>()
                && is_blocked_ip(ip, allow_loopback_for_test)
            {
                return Err(SomaError::InvalidRequest(format!(
                    "SSRF protection blocked IP address '{ip}'"
                )));
            }
        }
        None => {
            return Err(SomaError::InvalidRequest("URL missing host".to_string()));
        }
    }

    let deadline = Duration::from_millis(
        if timeout_ms == 0 {
            DEFAULT_WEB_FETCH_TIMEOUT_MS
        } else {
            timeout_ms
        }
        .clamp(MIN_WEB_FETCH_TIMEOUT_MS, MAX_WEB_FETCH_TIMEOUT_MS),
    );
    let started = Instant::now();

    let resolved: Vec<SocketAddr> = timeout(deadline, lookup_host((bare_host.as_str(), port)))
        .await
        .map_err(|_| SomaError::Io("timed out resolving target host".to_string()))?
        .map_err(|err| SomaError::Io(format!("DNS resolution failed for '{bare_host}': {err}")))?
        .collect();

    if resolved.is_empty() {
        return Err(SomaError::Io(format!(
            "DNS resolution returned no addresses for '{bare_host}'"
        )));
    }
    for addr in &resolved {
        if is_blocked_ip(addr.ip(), allow_loopback_for_test) {
            return Err(SomaError::InvalidRequest(format!(
                "SSRF protection blocked resolved IP address '{}'",
                addr.ip()
            )));
        }
    }

    let target_addr = resolved[0];
    let path_and_query = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };
    let host_header = match parsed.port() {
        Some(p) => format!("{raw_host}:{p}"),
        None => raw_host.to_string(),
    };

    let request = Request::builder()
        .method(Method::GET)
        .uri(path_and_query)
        .header(HOST, host_header)
        .header(
            ACCEPT,
            "text/html, text/plain, application/json;q=0.9, */*;q=0.5",
        )
        .header(USER_AGENT, "axon-soma/0.1")
        .body(Full::new(Bytes::new()))
        .map_err(|err| SomaError::Io(format!("failed to build HTTP GET request: {err}")))?;

    let remaining = deadline.saturating_sub(started.elapsed());
    let is_https = parsed.scheme() == "https";
    let resp = timeout(remaining, async {
        // Connect directly to the validated SocketAddr to prevent DNS rebinding.
        let tcp = TcpStream::connect(target_addr).await.map_err(|err| {
            SomaError::Io(format!("TCP connect to {target_addr} failed: {err}"))
        })?;
        if is_https {
            let tls_config = Arc::new(build_rustls_client_config()?);
            let server_name = ServerName::try_from(bare_host.clone()).map_err(|err| {
                SomaError::InvalidRequest(format!("invalid TLS server name '{bare_host}': {err}"))
            })?;
            let connector = TlsConnector::from(tls_config);
            let tls_stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|err| SomaError::Io(format!("TLS handshake failed: {err}")))?;
            send_http1(tls_stream, request).await
        } else {
            send_http1(tcp, request).await
        }
    })
    .await
    .map_err(|_| {
        SomaError::Io(format!(
            "web fetch timed out after {}ms",
            deadline.as_millis()
        ))
    })??;

    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string();

    let byte_cap = max_bytes.clamp(1, MAX_WEB_FETCH_BYTES);
    let mut body = resp.into_body();
    let mut raw_bytes = Vec::new();
    let mut truncated = false;

    loop {
        let rem = deadline.saturating_sub(started.elapsed());
        if rem.is_zero() {
            return Err(SomaError::Io(format!(
                "web fetch body timed out after {}ms",
                deadline.as_millis()
            )));
        }
        let next_frame = timeout(rem, body.frame())
            .await
            .map_err(|_| SomaError::Io("timed out reading web fetch response body".to_string()))?;
        let Some(frame_res) = next_frame else {
            break;
        };
        let frame = frame_res
            .map_err(|err| SomaError::Io(format!("web fetch body read error: {err}")))?;
        if let Ok(data) = frame.into_data() {
            if data.is_empty() {
                continue;
            }
            let remaining_cap = byte_cap.saturating_sub(raw_bytes.len());
            if remaining_cap == 0 {
                truncated = true;
                break;
            }
            if data.len() > remaining_cap {
                raw_bytes.extend_from_slice(&data[..remaining_cap]);
                truncated = true;
                break;
            }
            raw_bytes.extend_from_slice(&data);
        }
    }

    let bytes_read = raw_bytes.len();
    let raw_text = String::from_utf8_lossy(&raw_bytes);
    let is_html = content_type.to_ascii_lowercase().contains("html")
        || (content_type.is_empty() && looks_like_html(&raw_text));
    let text = if is_html {
        html_to_text(&raw_text)
    } else {
        raw_text.into_owned()
    };

    Ok(WebFetchResult {
        url: parsed.to_string(),
        status,
        content_type,
        text,
        truncated,
        bytes_read,
    })
}

async fn send_http1<S>(
    stream: S,
    request: Request<Full<Bytes>>,
) -> Result<Response<Incoming>, SomaError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|err| SomaError::Io(format!("HTTP/1.1 handshake failed: {err}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .send_request(request)
        .await
        .map_err(|err| SomaError::Io(format!("HTTP/1.1 request failed: {err}")))
}

fn is_blocked_ip(ip: IpAddr, allow_loopback_for_test: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4, allow_loopback_for_test),
        IpAddr::V6(v6) => is_blocked_ipv6(v6, allow_loopback_for_test),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr, allow_loopback_for_test: bool) -> bool {
    if ip.is_loopback() {
        return !allow_loopback_for_test;
    }
    let [a, b, _, _] = ip.octets();
    // Unspecified / current network (/8)
    a == 0
        // RFC 1918 Class A private range (/8)
        || a == 10
        // RFC 1918 Class B private range (/12)
        || (a == 172 && (16..=31).contains(&b))
        // RFC 1918 Class C private range (/16)
        || (a == 192 && b == 168)
        // IPv4 link-local / cloud metadata range (/16)
        || (a == 169 && b == 254)
        // CGNAT / RFC 6598 shared address space (/10)
        || (a == 100 && (64..=127).contains(&b))
        // Multicast (/4), reserved (/4), and broadcast
        || ip.is_multicast()
        || ip.is_broadcast()
        || a >= 240
}

fn is_blocked_ipv6(ip: Ipv6Addr, allow_loopback_for_test: bool) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4, allow_loopback_for_test);
    }
    if ip.is_loopback() {
        return !allow_loopback_for_test;
    }
    if ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    let first = ip.segments()[0];
    // fc00::/7 (Unique Local Address)
    let is_ula = (first & 0xfe00) == 0xfc00;
    // fe80::/10 (Link-Local)
    let is_link_local = (first & 0xffc0) == 0xfe80;
    is_ula || is_link_local
}

fn looks_like_html(text: &str) -> bool {
    let prefix: String = text
        .trim_start()
        .chars()
        .take(16)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    prefix.starts_with("<!doctype html") || prefix.starts_with("<html")
}

/// Converts HTML into cleaned plain text by stripping `<script>`, `<style>`, `<noscript>`,
/// HTML comments, and tags, decoding common HTML entities, and collapsing excessive whitespace.
#[must_use]
pub fn html_to_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(len / 2);

    while i < len {
        if bytes[i] == b'<' {
            // HTML comment: <!-- ... -->
            if html[i..].starts_with("<!--") {
                if let Some(end_rel) = html[i + 4..].find("-->") {
                    i += 4 + end_rel + 3;
                } else {
                    break;
                }
                continue;
            }

            // Find tag end '>'
            let Some(gt_rel) = html[i..].find('>') else {
                break;
            };
            let tag_inner = html[i + 1..i + gt_rel].trim();
            let tag_name = extract_tag_name(tag_inner);
            i += gt_rel + 1;

            // Skip entire body of <script>, <style>, <noscript>
            if matches!(tag_name.as_str(), "script" | "style" | "noscript")
                && !tag_inner.starts_with('/')
                && !tag_inner.ends_with('/')
            {
                i = skip_until_closing_tag(html, i, &tag_name);
                continue;
            }

            if is_block_tag(&tag_name) {
                out.push('\n');
            }
        } else {
            let next_lt = html[i..].find('<').map_or(len, |rel| i + rel);
            out.push_str(&html[i..next_lt]);
            i = next_lt;
        }
    }

    let decoded = decode_html_entities(&out);
    collapse_whitespace(&decoded)
}

fn extract_tag_name(tag_inner: &str) -> String {
    let trimmed = tag_inner.trim_start_matches('/').trim_start();
    trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == ':')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn skip_until_closing_tag(html: &str, start: usize, tag: &str) -> usize {
    let rest = &html[start..];
    let lower = rest.to_ascii_lowercase();
    let needle = format!("</{tag}");
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let after_name = pos + needle.len();
        let next_byte = lower.as_bytes().get(after_name).copied();
        if matches!(
            next_byte,
            None | Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')
        ) {
            if let Some(gt_rel) = lower[after_name..].find('>') {
                return start + after_name + gt_rel + 1;
            }
            return html.len();
        }
        search_from = after_name;
    }
    html.len()
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "br"
            | "hr"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "td"
            | "th"
            | "table"
            | "thead"
            | "tbody"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "nav"
            | "main"
            | "aside"
            | "blockquote"
            | "pre"
            | "title"
            | "dt"
            | "dd"
    )
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let bytes = input.as_bytes();

    while cursor < bytes.len() {
        if bytes[cursor] == b'&' {
            let rest = &input[cursor..];
            if let Some(after) = rest.strip_prefix("&amp;") {
                out.push('&');
                cursor = input.len() - after.len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("&lt;") {
                out.push('<');
                cursor = input.len() - after.len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("&gt;") {
                out.push('>');
                cursor = input.len() - after.len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("&quot;") {
                out.push('"');
                cursor = input.len() - after.len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("&#39;") {
                out.push('\'');
                cursor = input.len() - after.len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("&apos;") {
                out.push('\'');
                cursor = input.len() - after.len();
                continue;
            }
            if let Some(after) = rest.strip_prefix("&nbsp;") {
                out.push(' ');
                cursor = input.len() - after.len();
                continue;
            }
        }
        let ch = input[cursor..].chars().next().unwrap_or('\0');
        out.push(ch);
        cursor += ch.len_utf8();
    }
    out
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    let mut pending_newline = false;

    for ch in input.chars() {
        if ch == '\n' || ch == '\r' {
            if !out.is_empty() {
                pending_newline = true;
                pending_space = false;
            }
        } else if ch.is_whitespace() {
            if !out.is_empty() && !pending_newline {
                pending_space = true;
            }
        } else {
            if pending_newline {
                out.push('\n');
                pending_newline = false;
                pending_space = false;
            } else if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::net::SocketAddr;

    use http::{Response, StatusCode};
    use http_body_util::Full;
    use hyper::body::Bytes;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn_mock_web_server(
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr: SocketAddr = listener.local_addr().expect("local addr");
        let body = Arc::new(body);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body_ref = Arc::clone(&body);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |_req| {
                        let bytes = Bytes::copy_from_slice(&body_ref);
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, content_type)
                                    .body(Full::new(bytes))
                                    .expect("build response"),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        (format!("http://{addr}/page"), task)
    }

    #[tokio::test]
    async fn ssrf_rejects_loopback_private_link_local_ipv6_and_non_http_schemes() {
        let private_a = std::net::Ipv4Addr::new(10, 0, 0, 1);
        let private_b = std::net::Ipv4Addr::new(172, 16, 0, 5);
        let private_c = std::net::Ipv4Addr::new(192, 168, 1, 1);
        let link_local = std::net::Ipv4Addr::new(169, 254, 169, 254);
        let cgnat = std::net::Ipv4Addr::new(100, 64, 0, 1);
        let blocked_urls = [
            "http://127.0.0.1/secret".to_string(),
            "http://localhost:8080/admin".to_string(),
            "http://sub.localhost/test".to_string(),
            format!("http://{private_a}/internal"),
            format!("http://{private_b}/internal"),
            format!("http://{private_c}/router"),
            format!("http://{link_local}/latest/meta-data/"),
            format!("http://{cgnat}/cgnat"),
            "http://0.0.0.0/".to_string(),
            "http://[::1]:8080/".to_string(),
            "http://[::ffff:127.0.0.1]/".to_string(),
            format!("http://[::ffff:{link_local}]/"),
            "http://[fc00::1]/".to_string(),
            "http://[fe80::1]/".to_string(),
            "file:///etc/passwd".to_string(),
            "ftp://example.com/file.txt".to_string(),
            "http://user:pass@example.com/".to_string(),
        ];

        for url in &blocked_urls {
            match fetch_url_text(url, 4096, 2_000).await {
                Err(SomaError::InvalidRequest(_)) => {}
                other => panic!("expected SSRF InvalidRequest rejection for {url}, got {other:?}"),
            }
        }
    }

    #[test]
    fn html_to_text_strips_scripts_styles_comments_tags_and_decodes_entities() {
        let html = concat!(
            "<!DOCTYPE html><html><head>",
            "<title>Axon &amp; Soma</title>",
            "<style>.hidden { display: none; }</style>",
            "<script type=\"text/javascript\">alert('x < y');</script>",
            "<noscript>Enable JS</noscript>",
            "</head><body>",
            "<!-- secret comment -->",
            "<h1>Hello   &lt;World&gt;</h1>",
            "<p>Quoted &quot;text&quot; &amp; &#39;single&#39;&nbsp;&nbsp;space.</p>",
            "</body></html>"
        );

        let cleaned = html_to_text(html);
        assert!(!cleaned.contains("display: none"));
        assert!(!cleaned.contains("alert"));
        assert!(!cleaned.contains("Enable JS"));
        assert!(!cleaned.contains("secret comment"));
        assert!(!cleaned.contains("<h1>"));
        assert!(cleaned.contains("Axon & Soma"));
        assert!(cleaned.contains("Hello <World>"));
        assert!(cleaned.contains("Quoted \"text\" & 'single' space."));
    }

    #[tokio::test]
    async fn loopback_mock_fetch_cleans_html_and_enforces_truncation() {
        let html = "<html><body><script>bad()</script><h1>Docs</h1><p>A &amp; B</p></body></html>";
        let (url, server_task) =
            spawn_mock_web_server("text/html; charset=utf-8", html.as_bytes().to_vec()).await;

        let res = fetch_url_text_with_options(&url, 4096, 5_000, true)
            .await
            .expect("fetch loopback html");
        assert_eq!(res.status, 200);
        assert!(!res.truncated);
        assert_eq!(res.bytes_read, html.len());
        assert!(res.text.contains("Docs"));
        assert!(res.text.contains("A & B"));
        assert!(!res.text.contains("bad()"));
        server_task.abort();

        // Test max_bytes truncation and MAX_WEB_FETCH_BYTES cap.
        let large_body = vec![b'a'; MAX_WEB_FETCH_BYTES + 1024];
        let (large_url, large_task) = spawn_mock_web_server("text/plain", large_body).await;

        let capped_small = fetch_url_text_with_options(&large_url, 128, 5_000, true)
            .await
            .expect("fetch with small max_bytes");
        assert!(capped_small.truncated);
        assert_eq!(capped_small.bytes_read, 128);
        assert_eq!(capped_small.text.len(), 128);

        let capped_max =
            fetch_url_text_with_options(&large_url, MAX_WEB_FETCH_BYTES * 2, 5_000, true)
                .await
                .expect("fetch exceeding MAX_WEB_FETCH_BYTES");
        assert!(capped_max.truncated);
        assert_eq!(capped_max.bytes_read, MAX_WEB_FETCH_BYTES);

        large_task.abort();
    }
}
