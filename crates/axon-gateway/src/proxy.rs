//! Pure-Rust HTTP/HTTPS proxy resolution (`HTTPS_PROXY`/`HTTP_PROXY`/`NO_PROXY`
//! and cached Windows system proxy) plus `HTTP CONNECT` tunneling.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use http::header::PROXY_AUTHORIZATION;
use http::{HeaderValue, Request, Uri};
use http_body_util::Full;
use hyper::body::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

use crate::GatewayError;
use crate::proxy_match::{format_authority, windows_override_matches};
#[cfg(test)]
pub(crate) use crate::proxy_match::{
    glob_matches, is_loopback_host, no_proxy_matches, parse_proxy_value,
};
#[cfg(not(test))]
use crate::proxy_match::{is_loopback_host, no_proxy_matches, parse_proxy_value};
use axon_protocol::base64_encode;

const MAX_CONNECT_RESPONSE_BYTES: usize = 16 * 1024;
#[cfg(windows)]
const SYSTEM_PROXY_CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyEndpoint {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) basic_auth: Option<String>,
}

impl ProxyEndpoint {
    pub(crate) fn host_port_key(&self) -> (String, u16) {
        (self.host.to_ascii_lowercase(), self.port)
    }

    pub(crate) fn auth_header_value(&self) -> Result<Option<HeaderValue>, GatewayError> {
        let Some(ref raw) = self.basic_auth else {
            return Ok(None);
        };
        let encoded = base64_encode(raw.as_bytes());
        let val = HeaderValue::from_str(&format!("Basic {encoded}"))
            .map_err(|e| GatewayError::InvalidConfig(format!("invalid proxy auth header: {e}")))?;
        Ok(Some(val))
    }

    fn err(&self, stage: &str, detail: impl std::fmt::Display) -> GatewayError {
        GatewayError::Transport(format!(
            "proxy {}:{} {stage}: {detail}",
            self.host, self.port
        ))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WinProxySettings {
    pub(crate) proxy_server: String,
    pub(crate) proxy_override: Option<String>,
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
}

#[cfg(windows)]
async fn read_windows_system_proxy() -> Option<WinProxySettings> {
    use std::os::windows::process::CommandExt;
    if first_non_empty_env(&["AXON_DISABLE_SYSTEM_PROXY"])
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return None;
    }
    type WinProxyCache = Option<(Instant, Option<WinProxySettings>)>;
    static CACHE: OnceLock<Mutex<WinProxyCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = cache.lock()
        && let Some((ts, ref cached)) = *g
        && ts.elapsed() < SYSTEM_PROXY_CACHE_TTL
    {
        return cached.clone();
    }
    let fetched = tokio::task::spawn_blocking(|| {
        let out = std::process::Command::new("reg.exe")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            ])
            .creation_flags(0x0800_0000)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| parse_windows_reg_proxy(&String::from_utf8_lossy(&out.stdout)))?
    })
    .await
    .ok()
    .flatten();
    if let Ok(mut g) = cache.lock() {
        *g = Some((Instant::now(), fetched.clone()));
    }
    fetched
}

#[cfg(any(windows, test))]
pub(crate) fn parse_windows_reg_proxy(output: &str) -> Option<WinProxySettings> {
    let (mut en, mut srv, mut ov) = (false, None, None);
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(_kind)) = (parts.next(), parts.next()) else {
            continue;
        };
        let val = parts.collect::<Vec<_>>().join(" ");
        let t = val.trim();
        match name.to_ascii_lowercase().as_str() {
            "proxyenable" => en = matches!(t.to_ascii_lowercase().as_str(), "0x1" | "1"),
            "proxyserver" if !t.is_empty() => srv = Some(t.to_string()),
            "proxyoverride" if !t.is_empty() => ov = Some(t.to_string()),
            _ => {}
        }
    }
    if en {
        Some(WinProxySettings {
            proxy_server: srv?,
            proxy_override: ov,
        })
    } else {
        None
    }
}

pub(crate) async fn resolve_proxy_for_url(url: &Url) -> Option<ProxyEndpoint> {
    let (host, port) = (url.host_str()?, url.port_or_known_default()?);
    if is_loopback_host(host) {
        return None;
    }
    if first_non_empty_env(&["NO_PROXY", "no_proxy"])
        .is_some_and(|n| no_proxy_matches(host, port, &n))
    {
        return None;
    }
    let scheme = url.scheme();
    let keys: &[&str] = if scheme.eq_ignore_ascii_case("https") {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    if let Some(raw) = first_non_empty_env(keys) {
        return parse_proxy_value(&raw, scheme);
    }
    #[cfg(windows)]
    if let Some(win) = read_windows_system_proxy().await {
        if win
            .proxy_override
            .as_deref()
            .is_some_and(|ov| windows_override_matches(host, ov))
        {
            return None;
        }
        return parse_proxy_value(&win.proxy_server, scheme);
    }
    let _ = windows_override_matches;
    None
}

pub(crate) async fn connect_http_tunnel(
    proxy: &ProxyEndpoint,
    host: &str,
    port: u16,
) -> Result<TcpStream, GatewayError> {
    let mut tcp = TcpStream::connect((proxy.host.as_str(), proxy.port))
        .await
        .map_err(|e| proxy.err("TCP connect failed", e))?;
    let _ = tcp.set_nodelay(true);
    let auth_line = match proxy.auth_header_value()? {
        Some(v) => format!(
            "Proxy-Authorization: {}\r\n",
            v.to_str()
                .map_err(|e| GatewayError::InvalidConfig(format!("invalid proxy auth: {e}")))?
        ),
        None => String::new(),
    };
    let authority = format_authority(host, port);
    let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth_line}\r\n");
    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| proxy.err("CONNECT write failed", e))?;
    tcp.flush()
        .await
        .map_err(|e| proxy.err("CONNECT flush failed", e))?;
    // Read 1 byte at a time until \r\n\r\n so no TLS bytes are over-read.
    let (mut header, mut b) = (Vec::with_capacity(256), [0u8; 1]);
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() >= MAX_CONNECT_RESPONSE_BYTES {
            return Err(proxy.err("CONNECT response too large", MAX_CONNECT_RESPONSE_BYTES));
        }
        tcp.read_exact(&mut b)
            .await
            .map_err(|e| proxy.err("CONNECT response failed", e))?;
        header.push(b[0]);
    }
    let text = String::from_utf8_lossy(&header);
    let status = text.lines().next().unwrap_or("").trim();
    if !(status.starts_with("HTTP/1.1 2") || status.starts_with("HTTP/1.0 2")) {
        return Err(proxy.err(&format!("rejected CONNECT to {authority}"), status));
    }
    Ok(tcp)
}

pub(crate) fn rewrite_request_for_http_proxy(
    req: &mut Request<Full<Bytes>>,
    target_url: &Url,
    proxy: &ProxyEndpoint,
) -> Result<(), GatewayError> {
    let host = target_url
        .host_str()
        .ok_or_else(|| GatewayError::InvalidConfig("endpoint_url missing host".into()))?;
    let port = target_url
        .port_or_known_default()
        .ok_or_else(|| GatewayError::InvalidConfig("missing port".into()))?;
    let pq = req
        .uri()
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let abs = format!(
        "{}://{}{pq}",
        target_url.scheme(),
        format_authority(host, port)
    );
    *req.uri_mut() = abs
        .parse::<Uri>()
        .map_err(|e| GatewayError::InvalidConfig(format!("invalid proxy URI: {e}")))?;
    if let Some(auth_val) = proxy.auth_header_value()? {
        req.headers_mut().insert(PROXY_AUTHORIZATION, auth_val);
    }
    Ok(())
}
