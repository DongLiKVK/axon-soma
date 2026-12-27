//! Pure string matching, proxy URL parsing, and Basic-auth Base64 encoding helpers.

use url::Url;

use crate::proxy::ProxyEndpoint;

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1" | "0.0.0.0") || h.ends_with(".localhost")
}

pub(crate) fn no_proxy_matches(host: &str, port: u16, no_proxy: &str) -> bool {
    let target = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if target.is_empty() {
        return false;
    }
    no_proxy.split([',', ';']).map(str::trim).any(|raw| {
        if raw.is_empty() {
            return false;
        }
        if raw == "*" {
            return true;
        }
        let (ph, pp) = split_host_and_optional_port(raw);
        if pp.is_some_and(|p| p != port) {
            return false;
        }
        let pat = ph.trim_matches(['[', ']']).to_ascii_lowercase();
        if pat.is_empty() {
            return false;
        }
        if let Some(suffix) = pat.strip_prefix('.') {
            target == suffix || target.ends_with(&format!(".{suffix}"))
        } else if pat.contains('*') {
            glob_matches(&pat, &target)
        } else {
            target == pat || target.ends_with(&format!(".{pat}"))
        }
    })
}

fn split_host_and_optional_port(entry: &str) -> (&str, Option<u16>) {
    if let Some(end) = entry.strip_prefix('[').and_then(|r| r.find(']')) {
        let port = entry[end + 2..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok());
        return (&entry[..=end + 1], port);
    }
    if let Some((h, p)) = entry.rsplit_once(':')
        && !h.contains(':')
        && let Ok(port) = p.parse()
    {
        return (h, Some(port));
    }
    (entry, None)
}

pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.to_ascii_lowercase(), text.to_ascii_lowercase());
    let (pb, tb) = (p.as_bytes(), t.as_bytes());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < tb.len() {
        if pi < pb.len() && pb[pi] == tb[ti] {
            (pi, ti) = (pi + 1, ti + 1);
        } else if pi < pb.len() && pb[pi] == b'*' {
            (star, mark, pi) = (Some(pi), ti, pi + 1);
        } else if let Some(si) = star {
            (pi, mark, ti) = (si + 1, mark + 1, mark + 1);
        } else {
            return false;
        }
    }
    pb[pi..].iter().all(|&b| b == b'*')
}

pub(crate) fn windows_override_matches(host: &str, override_raw: &str) -> bool {
    let target = host.trim().trim_matches(['[', ']']);
    override_raw
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .any(|pat| {
            (pat.eq_ignore_ascii_case("<local>") && !target.contains('.'))
                || glob_matches(pat, target)
        })
}

pub(crate) fn parse_proxy_value(raw: &str, scheme: &str) -> Option<ProxyEndpoint> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let scheme_lc = scheme.to_ascii_lowercase();
    if (s.contains('=') && s.contains(';')) || s.starts_with("http=") || s.starts_with("https=") {
        let (mut matched, mut fallback) = (None, None);
        for item in s.split(';').map(str::trim).filter(|x| !x.is_empty()) {
            match item.split_once('=') {
                Some((k, v)) if k.trim().eq_ignore_ascii_case(&scheme_lc) => {
                    matched = Some(v.trim());
                    break;
                }
                None if fallback.is_none() => fallback = Some(item),
                _ => {}
            }
        }
        return parse_single_proxy_endpoint(matched.or(fallback)?);
    }
    parse_single_proxy_endpoint(s)
}

fn parse_single_proxy_endpoint(raw: &str) -> Option<ProxyEndpoint> {
    let s = raw.trim();
    let candidate = if s.contains("://") {
        s.to_string()
    } else {
        format!("http://{s}")
    };
    let parsed = Url::parse(&candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.trim_matches(['[', ']']).to_string();
    if host.is_empty() {
        return None;
    }
    let basic_auth = (!parsed.username().is_empty() || parsed.password().is_some()).then(|| {
        let u = percent_decode(parsed.username());
        let p = parsed.password().map(percent_decode).unwrap_or_default();
        format!("{u}:{p}")
    });
    Some(ProxyEndpoint {
        host,
        port: parsed.port().unwrap_or(8080),
        basic_auth,
    })
}

fn percent_decode(input: &str) -> String {
    let (bytes, mut out, mut i) = (input.as_bytes(), Vec::with_capacity(input.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((h << 4) | l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn format_authority(host: &str, port: u16) -> String {
    let clean = host.trim_matches(['[', ']']);
    if clean.contains(':') {
        format!("[{clean}]:{port}")
    } else {
        format!("{clean}:{port}")
    }
}
