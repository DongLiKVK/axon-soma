use std::collections::BTreeMap;
use std::process::Command;

const SENSITIVE_ENV_PREFIXES: &[&str] = &[
    "AXON_",
    "SOMA_INTERNAL_",
    "AWS_SECRET_",
    "AWS_SESSION_",
    "LD_",
    "DYLD_",
];

const SENSITIVE_ENV_EXACT: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "SSH_AUTH_SOCK",
    "NODE_OPTIONS",
];

const SENSITIVE_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_PRIVATE_KEY",
    "_ACCESS_KEY",
];

#[cfg(windows)]
const BASELINE_ENV_KEYS: &[&str] = &["PATH", "SYSTEMROOT", "COMSPEC", "TEMP", "TMP", "PATHEXT"];

#[cfg(not(windows))]
const BASELINE_ENV_KEYS: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG"];

pub(crate) fn apply_sanitized_env(cmd: &mut Command, env_keys: &[String]) {
    let vars = collect_sanitized_env(env_keys, |k| std::env::var_os(k));
    cmd.env_clear();
    for (k, v) in vars {
        cmd.env(k, v);
    }
}

pub(crate) fn collect_sanitized_env<F>(
    env_keys: &[String],
    lookup: F,
) -> BTreeMap<String, std::ffi::OsString>
where
    F: Fn(&str) -> Option<std::ffi::OsString>,
{
    let mut out = BTreeMap::new();
    for key in BASELINE_ENV_KEYS {
        if let Some(val) = lookup(key) {
            out.insert((*key).to_string(), val);
        }
    }
    for raw_key in env_keys {
        let key = raw_key.trim();
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            continue;
        }
        if is_sensitive_env_key(key) {
            continue;
        }
        if let Some(val) = lookup(key) {
            out.insert(key.to_string(), val);
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn apply_workspace_command_sanitized_env(cmd: &mut Command) {
    let safe_vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(key, _)| !is_sensitive_env_key(&key.to_string_lossy()))
        .collect();
    cmd.env_clear();
    for (k, v) in safe_vars {
        cmd.env(k, v);
    }
}

pub(crate) fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_ENV_EXACT.iter().any(|exact| upper == *exact)
        || SENSITIVE_ENV_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        || SENSITIVE_ENV_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
}

/// Applies L0 secret redaction to outbound text returned by MCP servers.
#[must_use]
pub fn redact_mcp_output(input: &str) -> String {
    let mut out = redact_bearer_tokens(input);
    for prefix in ["sk-", "ghp_", "mdcg1.", "tk_", "AKIA"] {
        out = redact_prefixed_tokens(&out, prefix);
    }
    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let lower = input.to_ascii_lowercase();
    while let Some(rel) = lower[cursor..].find("bearer ") {
        let start = cursor + rel;
        let token_start = start + "bearer ".len();
        result.push_str(&input[cursor..token_start]);
        let rest = &input[token_start..];
        let token_len = rest
            .bytes()
            .take_while(|b| {
                !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b',' | b'}' | b')' | b']')
            })
            .count();
        if token_len >= 8 {
            result.push_str("[REDACTED]");
            cursor = token_start + token_len;
        } else {
            result.push_str(&input[token_start..token_start + token_len]);
            cursor = token_start + token_len;
        }
    }
    result.push_str(&input[cursor..]);
    result
}

fn redact_prefixed_tokens(input: &str, prefix: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find(prefix) {
        let start = cursor + rel;
        let prev_is_word = input[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let rest = &input[start..];
        let token_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        let should_redact = !prev_is_word
            && if prefix == "AKIA" {
                token_len == 20
                    && rest[4..20]
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            } else {
                token_len >= prefix.len() + 12
            };
        result.push_str(&input[cursor..start]);
        if should_redact {
            result.push_str("[REDACTED]");
            cursor = start + token_len;
        } else {
            result.push_str(prefix);
            cursor = start + prefix.len();
        }
    }
    result.push_str(&input[cursor..]);
    result
}
