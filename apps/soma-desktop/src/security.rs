use std::borrow::Cow;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axon_protocol::sha256_hex;
use http::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, COOKIE, HOST, HeaderValue, ORIGIN,
    REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{HeaderMap, HeaderName, Request, StatusCode};

pub use crate::security_csp::{
    build_csp_header_for_html, extract_inline_scripts, inline_script_csp_hashes, sha256_csp_token,
};
use crate::security_csp::{constant_time_eq, is_allowed_loopback_host, is_allowed_loopback_origin};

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
        let canonical_path = collapse_leading_slashes(path);
        if !is_protected_api_path(canonical_path) {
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

        validate_content_length(req.headers(), canonical_path)?;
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

/// Collapses consecutive leading `/` bytes to a single leading `/`.
#[must_use]
pub fn collapse_leading_slashes(path: &str) -> &str {
    let trimmed = path.trim_start_matches('/');
    if trimmed.len() == path.len() {
        path
    } else {
        &path[path.len() - trimmed.len() - 1..]
    }
}

fn canonicalize_slashes(path: &str) -> Cow<'_, str> {
    if !path.contains("//") {
        return Cow::Borrowed(path);
    }
    let mut out = String::with_capacity(path.len());
    let mut prev_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push(ch);
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    Cow::Owned(out)
}

/// Returns `true` for high-privilege API and desktop control endpoints.
#[must_use]
pub fn is_protected_api_path(path: &str) -> bool {
    let canonical = collapse_leading_slashes(path);
    canonical == "/v1"
        || canonical.starts_with("/v1/")
        || canonical == "/desktop"
        || canonical.starts_with("/desktop/")
}

/// Returns the maximum allowed request body size in bytes for `path`.
#[must_use]
pub fn max_body_bytes_for_path(path: &str) -> usize {
    let canonical = canonicalize_slashes(path);
    match canonical.as_ref() {
        "/desktop/heartbeat"
        | "/desktop/window-closed"
        | "/desktop/pick-folder"
        | "/desktop/capture-screenshot"
        | "/desktop/notify"
        | "/desktop/reveal-path"
        | "/desktop/vault/delete"
        | "/desktop/gateway/activate"
        | "/desktop/gateway/test"
        | "/desktop/ui-prefs" => WINDOW_EVENT_MAX_BODY_BYTES,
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

#[cfg(test)]
mod tests {
    use super::*;
    use http::Uri;

    fn build_req(path: &str, headers: &[(&str, &str)]) -> Request<()> {
        let uri = Uri::builder()
            .path_and_query(path)
            .build()
            .expect("valid origin-form uri");
        let mut builder = Request::builder().method("POST").uri(uri);
        for &(name, value) in headers {
            builder = builder.header(name, value);
        }
        let req = builder.body(()).expect("request");
        assert_eq!(req.uri().path(), path);
        req
    }

    #[test]
    fn collapse_leading_slashes_normalizes_repeated_prefix() {
        assert_eq!(collapse_leading_slashes(""), "");
        assert_eq!(collapse_leading_slashes("/"), "/");
        assert_eq!(collapse_leading_slashes("///"), "/");
        assert_eq!(collapse_leading_slashes("/v1/sessions"), "/v1/sessions");
        assert_eq!(collapse_leading_slashes("//v1/sessions"), "/v1/sessions");
        assert_eq!(collapse_leading_slashes("///v1/gateway"), "/v1/gateway");
        assert_eq!(collapse_leading_slashes("//desktop/meta"), "/desktop/meta");
        assert_eq!(collapse_leading_slashes("v1/sessions"), "v1/sessions");
    }

    #[test]
    fn protected_api_path_detects_repeated_leading_slashes() {
        for path in [
            "//v1",
            "//v1/sessions",
            "///v1/gateway",
            "//desktop",
            "//desktop/meta",
            "///desktop/heartbeat",
            "/v1//attachments",
        ] {
            assert!(is_protected_api_path(path), "expected protected: {path}");
        }
        for path in ["/", "///", "/index.html", "//index.html", "//v10/foo"] {
            assert!(!is_protected_api_path(path), "expected unprotected: {path}");
        }
    }

    #[test]
    fn max_body_bytes_uses_canonical_slash_path() {
        assert_eq!(
            max_body_bytes_for_path("//desktop/heartbeat"),
            WINDOW_EVENT_MAX_BODY_BYTES
        );
        assert_eq!(
            max_body_bytes_for_path("///desktop//heartbeat"),
            WINDOW_EVENT_MAX_BODY_BYTES
        );
        assert_eq!(
            max_body_bytes_for_path("//v1/attachments"),
            ATTACHMENT_MAX_BODY_BYTES
        );
        assert_eq!(
            max_body_bytes_for_path("///v1/gateway"),
            DEFAULT_MAX_BODY_BYTES
        );
        assert_eq!(
            max_body_bytes_for_path("//desktop/meta"),
            DEFAULT_MAX_BODY_BYTES
        );
    }

    #[test]
    fn repeated_leading_slashes_cannot_bypass_auth_origin_fetch_or_body_limit() {
        let port = 4781;
        let host = "127.0.0.1:4781";
        let origin_ok = "http://127.0.0.1:4781";
        let sec = DesktopSecurity::new(port, true);
        let token = sec.auth_token().to_string();
        let over_default = (DEFAULT_MAX_BODY_BYTES + 1).to_string();
        let over_window = (WINDOW_EVENT_MAX_BODY_BYTES + 1).to_string();

        for path in ["//v1/sessions", "///v1/gateway", "//desktop/meta"] {
            let unauth = build_req(path, &[("host", host)]);
            let rej = sec.validate_request(&unauth).expect_err("must reject 401");
            assert_eq!(rej.status, StatusCode::UNAUTHORIZED, "path={path}");
            assert!(rej.www_authenticate, "path={path}");

            let wrong_tok = build_req(path, &[("host", host), (TOKEN_HEADER_NAME, "wrong")]);
            let rej = sec
                .validate_request(&wrong_tok)
                .expect_err("must reject wrong token");
            assert_eq!(rej.status, StatusCode::UNAUTHORIZED, "path={path}");

            let bad_origin = build_req(
                path,
                &[
                    ("host", host),
                    (TOKEN_HEADER_NAME, &token),
                    ("origin", "https://evil.example"),
                ],
            );
            let rej = sec
                .validate_request(&bad_origin)
                .expect_err("must reject cross-site origin");
            assert_eq!(rej.status, StatusCode::FORBIDDEN, "path={path}");

            let bad_fetch = build_req(
                path,
                &[
                    ("host", host),
                    (TOKEN_HEADER_NAME, &token),
                    ("sec-fetch-site", "cross-site"),
                ],
            );
            let rej = sec
                .validate_request(&bad_fetch)
                .expect_err("must reject cross-site fetch");
            assert_eq!(rej.status, StatusCode::FORBIDDEN, "path={path}");

            let too_big = build_req(
                path,
                &[
                    ("host", host),
                    (TOKEN_HEADER_NAME, &token),
                    ("origin", origin_ok),
                    ("sec-fetch-site", "same-origin"),
                    ("content-length", &over_default),
                ],
            );
            let rej = sec
                .validate_request(&too_big)
                .expect_err("must reject oversized body");
            assert_eq!(rej.status, StatusCode::PAYLOAD_TOO_LARGE, "path={path}");
        }

        for hb_path in ["//desktop/heartbeat", "/desktop//heartbeat"] {
            let hb_too_big = build_req(
                hb_path,
                &[
                    ("host", host),
                    (TOKEN_HEADER_NAME, &token),
                    ("content-length", &over_window),
                ],
            );
            let rej = sec
                .validate_request(&hb_too_big)
                .expect_err("must enforce window event limit");
            assert_eq!(rej.status, StatusCode::PAYLOAD_TOO_LARGE, "path={hb_path}");
        }
    }
}
