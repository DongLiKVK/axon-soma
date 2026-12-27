//! Pure-Rust redaction helpers for diagnostic bundles, endpoint URLs, and logs.

use std::net::{IpAddr, Ipv4Addr};

use url::Url;

/// Redacts common API keys, bearer tokens, private/link-local/CGNAT IPs, and user home path names.
#[must_use]
pub fn redact_diagnostics_text(input: &str) -> String {
    let pass1 = redact_secret_values(input);
    let pass2 = redact_home_paths(&pass1);
    redact_private_ips(&pass2)
}

/// Redacts userinfo, query parameters, loopback addresses, and private IPs from an endpoint URL.
#[must_use]
pub fn redact_endpoint_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return redact_diagnostics_text(trimmed);
    };
    let scheme = parsed.scheme();
    let host_repr = match parsed.host_str() {
        Some(h) => {
            let unbracketed = h.trim_matches(['[', ']']);
            if matches!(unbracketed, "127.0.0.1" | "::1" | "localhost") {
                "loopback".to_string()
            } else if is_private_ip_str(unbracketed) {
                "[REDACTED_PRIVATE_IP]".to_string()
            } else {
                unbracketed.to_string()
            }
        }
        None => "unknown".to_string(),
    };
    let port_repr = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
    let path = parsed.path();
    let path_repr = if path == "/" { "" } else { path };
    format!("{scheme}://{host_repr}{port_repr}{path_repr}")
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn redact_secret_values(input: &str) -> String {
    let mut out = redact_prefixed_tokens(input);
    for marker in [
        "bearer ",
        "api_key=",
        "api_key:",
        "api-key:",
        "x-api-key:",
        "x-goog-api-key:",
        "token=",
    ] {
        out = redact_after_case_insensitive_marker(&out, marker);
    }
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        concat!("sk", "-"),
        concat!("sk", "_"),
        concat!("AI", "za"),
        concat!("gh", "p_"),
        concat!("gh", "o_"),
        concat!("gh", "u_"),
        concat!("gh", "s_"),
        concat!("gh", "r_"),
        concat!("github_", "pat_"),
        concat!("xo", "xb-"),
        concat!("xo", "xp-"),
        concat!("xo", "xa-"),
        concat!("xo", "xr-"),
        concat!("xo", "xe-"),
        concat!("AK", "IA"),
        concat!("AS", "IA"),
        concat!("md", "cg1."),
        concat!("tk", "_"),
    ];
    let mut result = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let prev_is_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let mut matched = false;
        if !prev_is_word {
            for prefix in PREFIXES {
                if bytes[i..].len() >= prefix.len()
                    && bytes[i..i + prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
                {
                    let mut end = i + prefix.len();
                    while end < bytes.len() && is_token_char(bytes[end]) {
                        end += 1;
                    }
                    if end > i + prefix.len() {
                        result.push_str("[REDACTED_SECRET]");
                        i = end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            let ch = input[i..].chars().next().unwrap_or('\0');
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result
}

fn redact_after_case_insensitive_marker(input: &str, marker_lower: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mlen = marker_lower.len();
    let mut i = 0;
    while i < bytes.len() {
        if i + mlen <= bytes.len()
            && bytes[i..i + mlen].eq_ignore_ascii_case(marker_lower.as_bytes())
        {
            out.push_str(&input[i..i + mlen]);
            i += mlen;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'"' | b'\'') {
                out.push(bytes[i] as char);
                i += 1;
            }
            let start = i;
            while i < bytes.len() && is_token_char(bytes[i]) {
                i += 1;
            }
            if i > start {
                out.push_str("[REDACTED_SECRET]");
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_home_paths(input: &str) -> String {
    let mut out = input.to_string();
    for prefix in ["C:\\Users\\", "C:/Users/", "/Users/", "/home/"] {
        out = redact_single_home_prefix(&out, prefix);
    }
    out
}

fn redact_single_home_prefix(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lower_prefix = prefix.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let plen = prefix.len();
    let mut i = 0;
    while i < bytes.len() {
        if i + plen <= bytes.len()
            && bytes[i..i + plen].eq_ignore_ascii_case(lower_prefix.as_bytes())
        {
            let mut end = i + plen;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b'\\' | b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b',' | b';' | b')'
                )
            {
                end += 1;
            }
            if end > i + plen {
                out.push('~');
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_private_ip_str(host: &str) -> bool {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => is_private_ipv4(v4),
            IpAddr::V6(v6) => {
                let segs = v6.segments();
                (segs[0] & 0xfe00) == 0xfc00 || (segs[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

fn is_private_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
        || (a == 100 && (64..=127).contains(&b))
}

fn redact_private_ips(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Check private IPv6 prefixes (fe80::..., fc00::..., fdxx::...)
        let prev_is_hex = i > 0 && (bytes[i - 1].is_ascii_hexdigit() || bytes[i - 1] == b':');
        if !prev_is_hex
            && i + 5 <= bytes.len()
            && (bytes[i..i + 4].eq_ignore_ascii_case(b"fe80")
                || bytes[i..i + 4].eq_ignore_ascii_case(b"fc00")
                || (bytes[i..i + 2].eq_ignore_ascii_case(b"fd")
                    && bytes[i + 2].is_ascii_hexdigit()
                    && bytes[i + 3].is_ascii_hexdigit()))
            && bytes[i + 4] == b':'
        {
            let mut end = i;
            while end < bytes.len() && (bytes[end].is_ascii_hexdigit() || bytes[end] == b':') {
                end += 1;
            }
            let cand = &input[i..end];
            if cand.contains("::") || cand.matches(':').count() >= 2 {
                out.push_str("[REDACTED_PRIVATE_IP]");
                i = end;
                continue;
            }
        }
        // Check private IPv4 addresses
        let prev_is_digit_or_dot = i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.');
        if !prev_is_digit_or_dot && bytes[i].is_ascii_digit() {
            let mut end = i;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
                end += 1;
            }
            let cand = &input[i..end];
            if let Ok(v4) = cand.parse::<Ipv4Addr>()
                && is_private_ipv4(v4)
            {
                out.push_str("[REDACTED_PRIVATE_IP]");
                i = end;
                continue;
            }
            out.push_str(cand);
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
