use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axon_protocol::{base64_encode, sha256_hex};
use http::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, COOKIE, HOST, HeaderValue, ORIGIN,
    REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{HeaderMap, HeaderName, Request, StatusCode};

/// HttpOnly cookie storing the per-launch session token.
pub const SESSION_COOKIE_NAME: &str = "soma_session";

/// Custom request header accepted as an alternative to the session cookie.
pub const TOKEN_HEADER_NAME: &str = "x-soma-token";

/// Default maximum request body size for JSON and proxied endpoints (16 MiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum request body size for attachment uploads (32 MiB).
pub const ATTACHMENT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Maximum request body size for window lifecycle events (64 KiB).
pub const WINDOW_EVENT_MAX_BODY_BYTES: usize = 64 * 1024;

const INDEX_HTML_FOR_CSP: &str = include_str!("../ui/index.html");
const SEC_FETCH_SITE_HEADER: HeaderName = HeaderName::from_static("sec-fetch-site");
static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Reason a request was rejected by the desktop security layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityRejection {
    pub status: StatusCode,
    pub message: &'static str,
    pub www_authenticate: bool,
}

/// Per-server security state enforcing Host whitelisting, cross-site blocking,
/// per-launch token authentication, body size limits, and CSP response headers.
#[derive(Debug, Clone)]
pub struct DesktopSecurity {
    session_token: String,
    port: u16,
    enforce_auth: bool,
    csp_header: String,
}

impl DesktopSecurity {
    /// Creates a new security guard bound to `port`.
    #[must_use]
    pub fn new(port: u16, enforce_auth: bool) -> Self {
        Self {
            session_token: generate_session_token(),
            port,
            enforce_auth,
            csp_header: build_csp_header_for_html(INDEX_HTML_FOR_CSP),
        }
    }

    /// Returns the per-launch session token.
    #[must_use]
    pub fn auth_token(&self) -> &str {
        &self.session_token
    }

    /// Formats the `Set-Cookie` header value emitted on `GET /` and `GET /index.html`.
    #[must_use]
    pub fn session_cookie_header(&self) -> String {
        format!(
            "{SESSION_COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Strict",
            self.session_token
        )
    }

    /// Returns the precomputed `Content-Security-Policy` header value.
    #[must_use]
    pub fn csp_header(&self) -> &str {
        &self.csp_header
    }

    /// Validates Host whitelist, cross-site headers, session authentication, and `Content-Length`.
    pub fn validate_request<B>(&self, req: &Request<B>) -> Result<(), SecurityRejection> {
        self.validate_host(req.headers())?;

        let path = req.uri().path();
        if !is_protected_api_path(path) {
            return Ok(());
        }

        self.validate_origin(req.headers())?;
        self.validate_sec_fetch_site(req.headers())?;

        if self.enforce_auth && !self.has_valid_auth(req.headers()) {
            return Err(SecurityRejection {
                status: StatusCode::UNAUTHORIZED,
                message: "missing or invalid desktop session token",
                www_authenticate: true,
            });
        }

        validate_content_length(req.headers(), path)?;
        Ok(())
    }

    fn validate_host(&self, headers: &HeaderMap) -> Result<(), SecurityRejection> {
        let mut iter = headers.get_all(HOST).iter();
        let Some(host_val) = iter.next() else {
            return Err(forbidden("missing host header"));
        };
        if iter.next().is_some() {
            return Err(forbidden("multiple host headers forbidden"));
        }
        let Ok(raw_host) = host_val.to_str() else {
            return Err(forbidden("invalid host header"));
        };
        if is_allowed_loopback_host(raw_host.trim(), self.port) {
            Ok(())
        } else {
            Err(forbidden("forbidden host header"))
        }
    }

    fn validate_origin(&self, headers: &HeaderMap) -> Result<(), SecurityRejection> {
        for origin_val in headers.get_all(ORIGIN) {
            let Ok(raw_origin) = origin_val.to_str() else {
                return Err(forbidden("invalid origin header"));
            };
            if !is_allowed_loopback_origin(raw_origin.trim(), self.port) {
                return Err(forbidden("cross-site origin forbidden"));
            }
        }
        Ok(())
    }

    fn validate_sec_fetch_site(&self, headers: &HeaderMap) -> Result<(), SecurityRejection> {
        for fetch_site in headers.get_all(&SEC_FETCH_SITE_HEADER) {
            let Ok(raw) = fetch_site.to_str() else {
                return Err(forbidden("invalid sec-fetch-site header"));
            };
            let trimmed = raw.trim();
            if !trimmed.eq_ignore_ascii_case("same-origin") && !trimmed.eq_ignore_ascii_case("none")
            {
                return Err(forbidden("cross-site fetch metadata forbidden"));
            }
        }
        Ok(())
    }

    fn has_valid_auth(&self, headers: &HeaderMap) -> bool {
        let expected = self.session_token.as_bytes();

        for cookie_val in headers.get_all(COOKIE) {
            if let Ok(raw) = cookie_val.to_str() {
                for part in raw.split(';') {
                    if let Some((name, val)) = part.split_once('=')
                        && name.trim() == SESSION_COOKIE_NAME
                    {
                        let cleaned = val.trim().trim_matches('"');
                        if constant_time_eq(cleaned.as_bytes(), expected) {
                            return true;
                        }
                    }
                }
            }
        }

        for auth_val in headers.get_all(AUTHORIZATION) {
            if let Ok(raw) = auth_val.to_str() {
                let trimmed = raw.trim();
                if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                    let token = trimmed[7..].trim();
                    if constant_time_eq(token.as_bytes(), expected) {
                        return true;
                    }
                }
            }
        }

        for token_val in headers.get_all(TOKEN_HEADER_NAME) {
            if let Ok(raw) = token_val.to_str()
                && constant_time_eq(raw.trim().as_bytes(), expected)
            {
                return true;
            }
        }

        false
    }
}

fn forbidden(message: &'static str) -> SecurityRejection {
    SecurityRejection {
        status: StatusCode::FORBIDDEN,
        message,
        www_authenticate: false,
    }
}

fn validate_content_length(headers: &HeaderMap, path: &str) -> Result<(), SecurityRejection> {
    let limit = max_body_bytes_for_path(path) as u64;
    for val in headers.get_all(CONTENT_LENGTH) {
        let Ok(raw) = val.to_str() else {
            return Err(SecurityRejection {
                status: StatusCode::BAD_REQUEST,
                message: "invalid content-length header",
                www_authenticate: false,
            });
        };
        let Ok(parsed) = raw.trim().parse::<u64>() else {
            return Err(SecurityRejection {
                status: StatusCode::BAD_REQUEST,
                message: "invalid content-length header",
                www_authenticate: false,
            });
        };
        if parsed > limit {
            return Err(SecurityRejection {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                message: "request body exceeds limit",
                www_authenticate: false,
            });
        }
    }
    Ok(())
}

/// Returns `true` for high-privilege API and desktop control endpoints.
#[must_use]
pub fn is_protected_api_path(path: &str) -> bool {
    path == "/v1" || path.starts_with("/v1/") || path == "/desktop" || path.starts_with("/desktop/")
}

/// Returns the maximum allowed request body size in bytes for `path`.
#[must_use]
pub fn max_body_bytes_for_path(path: &str) -> usize {
    match path {
        "/desktop/heartbeat"
        | "/desktop/window-closed"
        | "/desktop/pick-folder"
        | "/desktop/capture-screenshot"
        | "/desktop/notify"
        | "/desktop/reveal-path"
        | "/desktop/vault/delete"
        | "/desktop/gateway/activate"
        | "/desktop/gateway/test" => WINDOW_EVENT_MAX_BODY_BYTES,
        "/v1/attachments" => ATTACHMENT_MAX_BODY_BYTES,
        _ => DEFAULT_MAX_BODY_BYTES,
    }
}

/// Applies standard defensive HTTP response headers and optional CSP.
pub fn apply_security_headers(headers: &mut HeaderMap, csp: Option<&str>) {
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if let Some(csp_val) = csp
        && let Ok(header_val) = HeaderValue::from_str(csp_val)
    {
        headers.insert(CONTENT_SECURITY_POLICY, header_val);
    }
}

/// Generates a 64-character lowercase hexadecimal (256-bit) per-launch session token
/// using pure safe Rust and OS-seeded entropy sources.
#[must_use]
pub fn generate_session_token() -> String {
    let mut pool = Vec::with_capacity(256);

    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                pool.extend_from_slice(&buf);
            }
        }
    }

    // Spawn two short-lived OS threads so each harvests a fresh OS CSPRNG thread seed
    // via `RandomState::new()` (on Windows, backed by BCryptGenRandom).
    let mut handles = Vec::with_capacity(2);
    for thread_idx in 0u64..2 {
        handles.push(std::thread::spawn(move || {
            let state = RandomState::new();
            let mut out = [0u8; 32];
            for tag in 0u64..4 {
                let val = state.hash_one((thread_idx, tag, Instant::now()));
                let offset = (tag as usize) * 8;
                out[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
            }
            out
        }));
    }
    for handle in handles {
        if let Ok(bytes) = handle.join() {
            pool.extend_from_slice(&bytes);
        }
    }

    // Mix current-thread RandomState, clocks, PID, and monotonic launch counter.
    let local_state = RandomState::new();
    for tag in 0u64..4 {
        pool.extend_from_slice(&local_state.hash_one(("soma-local", tag)).to_le_bytes());
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    pool.extend_from_slice(&nanos.to_le_bytes());
    pool.extend_from_slice(&std::process::id().to_le_bytes());
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    pool.extend_from_slice(&seq.to_le_bytes());
    let instant_hash = local_state.hash_one((Instant::now(), seq));
    pool.extend_from_slice(&instant_hash.to_le_bytes());

    sha256_hex(&pool)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_allowed_loopback_host(host: &str, port: u16) -> bool {
    let expected_v4 = format!("127.0.0.1:{port}");
    let expected_lh = format!("localhost:{port}");
    let expected_v6 = format!("[::1]:{port}");
    if host == expected_v4 || host.eq_ignore_ascii_case(&expected_lh) || host == expected_v6 {
        return true;
    }
    if port == 80 {
        return host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]";
    }
    false
}

fn is_allowed_loopback_origin(origin: &str, port: u16) -> bool {
    let Some(rest) = origin.strip_prefix("http://").or_else(|| {
        if origin.len() >= 7 && origin[..7].eq_ignore_ascii_case("http://") {
            Some(&origin[7..])
        } else {
            None
        }
    }) else {
        return false;
    };
    is_allowed_loopback_host(rest, port)
}

/// Extracts bodies of inline `<script>` elements (those without a `src` attribute).
#[must_use]
pub fn extract_inline_scripts(html: &str) -> Vec<&str> {
    let mut scripts = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;

    while let Some(rel_start) = lower[cursor..].find("<script") {
        let tag_start = cursor + rel_start;
        let after_name = tag_start + "<script".len();
        if after_name >= lower.len() {
            break;
        }
        let next_byte = lower.as_bytes()[after_name];
        if !matches!(next_byte, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
            cursor = after_name;
            continue;
        }
        let Some(rel_gt) = lower[after_name..].find('>') else {
            break;
        };
        let gt_pos = after_name + rel_gt;
        let attrs = &lower[after_name..gt_pos];
        let trimmed_attrs = attrs.trim();
        let is_self_closing = trimmed_attrs.ends_with('/');
        let has_src = has_src_attribute(trimmed_attrs);

        let body_start = gt_pos + 1;
        if is_self_closing {
            cursor = body_start;
            continue;
        }
        let Some(rel_close) = lower[body_start..].find("</script") else {
            break;
        };
        let body_end = body_start + rel_close;
        let close_after = body_end + "</script".len();
        let next_cursor = lower[close_after..]
            .find('>')
            .map_or(lower.len(), |off| close_after + off + 1);

        if !has_src {
            let body = &html[body_start..body_end];
            if !body.is_empty() {
                scripts.push(body);
            }
        }
        cursor = next_cursor;
    }

    scripts
}

fn has_src_attribute(attrs_lower: &str) -> bool {
    let bytes = attrs_lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &attrs_lower[name_start..i];
        if name == "src" {
            return true;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
        } else if i < bytes.len() && bytes[i] == b'/' {
            i += 1;
        }
    }
    false
}

/// Computes a CSP `'sha256-...'` source expression for `script_body`.
#[must_use]
pub fn sha256_csp_token(script_body: &str) -> String {
    let hex = sha256_hex(script_body.as_bytes());
    let bytes = decode_hex_32(&hex);
    format!("'sha256-{}'", base64_encode(&bytes))
}

fn decode_hex_32(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    let raw = hex.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(raw.get(i * 2).copied().unwrap_or(b'0'));
        let lo = hex_nibble(raw.get(i * 2 + 1).copied().unwrap_or(b'0'));
        *slot = (hi << 4) | lo;
    }
    out
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// Returns CSP `'sha256-...'` hashes for all inline `<script>` blocks in `html`.
///
/// Includes the WHATWG HTML5 LF-normalized hash first, and also includes the raw-byte
/// hash when CRLF/CR normalization changes the script bytes.
#[must_use]
pub fn inline_script_csp_hashes(html: &str) -> Vec<String> {
    let mut hashes = Vec::new();
    for body in extract_inline_scripts(html) {
        let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
        let norm_hash = sha256_csp_token(&normalized);
        if !hashes.contains(&norm_hash) {
            hashes.push(norm_hash);
        }
        if normalized.as_bytes() != body.as_bytes() {
            let raw_hash = sha256_csp_token(body);
            if !hashes.contains(&raw_hash) {
                hashes.push(raw_hash);
            }
        }
    }
    hashes
}

/// Builds a strict `Content-Security-Policy` header value for the given HTML document.
///
/// Never uses `'unsafe-inline'` in `script-src`; inline scripts are authorized exclusively
/// by SHA-256 hash. Preserves `frame-src http: https:` for the companion preview iframe.
#[must_use]
pub fn build_csp_header_for_html(html: &str) -> String {
    let hashes = inline_script_csp_hashes(html);
    let script_src = if hashes.is_empty() {
        "script-src 'self'".to_string()
    } else {
        format!("script-src 'self' {}", hashes.join(" "))
    };
    format!(
        "default-src 'self'; {script_src}; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self'; connect-src 'self'; frame-src http: https:; frame-ancestors 'none'; object-src 'none'; base-uri 'self'; form-action 'self'"
    )
}
