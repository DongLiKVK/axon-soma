use axon_protocol::{base64_encode, sha256_hex};

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn is_allowed_loopback_host(host: &str, port: u16) -> bool {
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

pub(crate) fn is_allowed_loopback_origin(origin: &str, port: u16) -> bool {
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
        let trimmed_attrs = lower[after_name..gt_pos].trim();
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
        if &attrs_lower[name_start..i] == "src" {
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
