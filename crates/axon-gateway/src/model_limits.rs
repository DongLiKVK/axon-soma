//! Dynamic per-model-family max output token defaults and runtime HTTP 400 ceiling learning.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use http::{Request, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use url::Url;

use crate::hardening::MAX_ERROR_BODY_BYTES;
use crate::transport::ActiveResponse;
use crate::{
    CancelToken, GatewayClient, GatewayError, extract_retry_after, http_status_error,
    is_retryable_error, is_retryable_status, sleep_with_cancel,
};

const MIN_LEARNED_OUTPUT_TOKENS: u64 = 256;
const FALLBACK_DEFAULT_OUTPUT_TOKENS: u64 = 8_192;
const MAX_ADAPT_RETRIES: usize = 2;

static LEARNED_LIMITS: OnceLock<RwLock<HashMap<(String, String), u64>>> = OnceLock::new();

fn learned_limits() -> &'static RwLock<HashMap<(String, String), u64>> {
    LEARNED_LIMITS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn endpoint_origin(endpoint_url: &str) -> String {
    let trimmed = endpoint_url.trim();
    if let Ok(url) = Url::parse(trimmed)
        && let Some(host) = url.host_str()
    {
        let scheme = url.scheme().to_ascii_lowercase();
        return match url.port() {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        };
    }
    trimmed.to_ascii_lowercase()
}

/// Normalizes a provider/model identifier for family matching and learned-limit keying.
#[must_use]
pub fn normalize_model_id(model_id: &str) -> String {
    let mut s = model_id.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("models/") {
        s = rest.to_string();
    }
    if let Some((_, rest)) = s.rsplit_once('/')
        && !rest.is_empty()
    {
        s = rest.to_string();
    }
    for prefix in [
        "us.anthropic.",
        "eu.anthropic.",
        "ap.anthropic.",
        "global.anthropic.",
        "anthropic.",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_string();
            break;
        }
    }
    if let Some((base, tail)) = s.rsplit_once(':')
        && !base.is_empty()
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        s = base.strip_suffix("-v1").unwrap_or(base).to_string();
    }
    s
}

/// Returns the default max output token ceiling for a model family when the caller
/// does not supply an explicit positive override.
#[must_use]
pub fn default_max_output_tokens_for_model(model_id: &str) -> u64 {
    let id = normalize_model_id(model_id);
    if id.is_empty() {
        return FALLBACK_DEFAULT_OUTPUT_TOKENS;
    }
    const EXACT: &[(&str, u64)] = &[
        ("deepseek-reasoner", 65_536),
        ("deepseek-chat", 8_192),
        ("claude-opus-4", 32_000),
        ("o1", 100_000),
    ];
    if let Some(&(_, cap)) = EXACT.iter().find(|&&(k, _)| k == id) {
        return cap;
    }
    // Ordered most-specific -> broadest prefix.
    const PREFIXES: &[(&str, u64)] = &[
        ("deepseek-reasoner-", 65_536),
        ("deepseek-r1", 65_536),
        ("deepseek-chat-", 8_192),
        ("deepseek-v3", 8_192),
        ("deepseek-coder", 8_192),
        ("claude-opus-4-6", 128_000),
        ("claude-opus-4.6", 128_000),
        ("claude-opus-4-5", 64_000),
        ("claude-opus-4.5", 64_000),
        ("claude-sonnet-4", 64_000),
        ("claude-haiku-4-5", 64_000),
        ("claude-haiku-4.5", 64_000),
        ("claude-3-7-sonnet", 64_000),
        ("claude-3.7-sonnet", 64_000),
        ("claude-opus-4-1", 32_000),
        ("claude-opus-4.1", 32_000),
        ("claude-opus-4-0", 32_000),
        ("claude-opus-4-2025", 32_000),
        ("claude-3-5-", 8_192),
        ("claude-3.5-", 8_192),
        ("claude-3-", 4_096),
        ("claude-", 16_384),
        ("gpt-5", 128_000),
        ("o3", 100_000),
        ("o4", 100_000),
        ("o1-2024", 100_000),
        ("o1-mini", 65_536),
        ("o1-preview", 32_768),
        ("gpt-4.1", 32_768),
        ("gpt-4o", 16_384),
        ("gpt-4", 4_096),
        ("gpt-3.5", 4_096),
        ("gemini-4", 65_536),
        ("gemini-3", 65_536),
        ("gemini-2.5", 65_536),
        ("gemini-2.0", 8_192),
        ("gemini-1.5", 8_192),
        ("qwen3", 32_768),
        ("qwq", 32_768),
        ("glm-5", 32_768),
        ("glm-4.7", 32_768),
        ("glm-4.6", 32_768),
        ("glm-4.5", 32_768),
        ("kimi-k2", 32_768),
        ("minimax-m", 32_768),
        ("grok-4", 32_768),
        ("grok-3", 32_768),
        ("qwen", 8_192),
        ("glm-4", 8_192),
        ("moonshot", 8_192),
        ("llama-4", 8_192),
        ("llama-3", 8_192),
        ("mistral", 8_192),
        ("codestral", 8_192),
    ];
    PREFIXES
        .iter()
        .find_map(|&(p, cap)| id.starts_with(p).then_some(cap))
        .unwrap_or(FALLBACK_DEFAULT_OUTPUT_TOKENS)
}

/// Returns `true` when an OpenAI Chat Completions model expects `max_completion_tokens`.
#[must_use]
pub fn uses_max_completion_tokens(model_id: &str) -> bool {
    let id = normalize_model_id(model_id);
    ["o1", "o3", "o4", "gpt-5"]
        .iter()
        .any(|p| id.starts_with(p))
}

/// Resolves the effective max output tokens for `(endpoint_url, model_id)`.
#[must_use]
pub fn resolve_max_output_tokens(endpoint_url: &str, model_id: &str, explicit: Option<u64>) -> u64 {
    if let Some(n) = explicit.filter(|&v| v > 0) {
        return n;
    }
    let key = (endpoint_origin(endpoint_url), normalize_model_id(model_id));
    if let Ok(map) = learned_limits().read()
        && let Some(&learned) = map.get(&key)
    {
        return learned;
    }
    default_max_output_tokens_for_model(model_id)
}

/// Records a runtime-learned upper bound for `(endpoint_url, model_id)`, floored at `256`.
pub fn record_learned_max_output_tokens(endpoint_url: &str, model_id: &str, cap: u64) {
    let clamped = cap.max(MIN_LEARNED_OUTPUT_TOKENS);
    let key = (endpoint_origin(endpoint_url), normalize_model_id(model_id));
    if let Ok(mut map) = learned_limits().write() {
        let entry = map.entry(key).or_insert(clamped);
        *entry = (*entry).min(clamped);
    }
}

/// Returns `true` when an HTTP 400 body signals `max_completion_tokens` must be used.
#[must_use]
pub fn is_max_tokens_param_unsupported(error_body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(error_body).to_ascii_lowercase();
    lower.contains("max_tokens") && lower.contains("max_completion_tokens")
}

fn parse_first_u64(s: &str) -> Option<u64> {
    let digits: String = s
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '_')
        .filter(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty())
        .then(|| digits.parse::<u64>().ok())
        .flatten()
}

fn extract_upper_bound(lower: &str, requested: u64) -> Option<u64> {
    let valid = |n: u64| n >= MIN_LEARNED_OUTPUT_TOKENS && n < requested;
    let mut rest = lower;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else { break };
        if let Some((_, hi_str)) = after[..close].split_once(',')
            && let Some(hi) = parse_first_u64(hi_str)
            && valid(hi)
        {
            return Some(hi);
        }
        rest = &after[close + 1..];
    }
    const MARKERS: &[&str] = &[
        "<=",
        ">",
        "at most ",
        "maximum of ",
        "maximum: ",
        "maximum is ",
        "max is ",
        "limit of ",
        "limit is ",
        "limit: ",
        "exceeds limit of ",
        "of ",
    ];
    for kw in MARKERS {
        let mut cur = lower;
        while let Some(pos) = cur.find(kw) {
            let after = &cur[pos + kw.len()..];
            if let Some(n) = parse_first_u64(after)
                && valid(n)
            {
                return Some(n);
            }
            cur = after;
        }
    }
    None
}

/// Parses an HTTP 400 error body complaining about max output token limits.
#[must_use]
pub fn parse_max_tokens_rejection(error_body: &[u8], requested: u64) -> Option<u64> {
    let lower = String::from_utf8_lossy(error_body).to_ascii_lowercase();
    let mentions_field = [
        "max_tokens",
        "max_output_tokens",
        "max_completion_tokens",
        "maxoutputtokens",
    ]
    .iter()
    .any(|k| lower.contains(k));
    let mentions_violation = [
        "range",
        "maximum",
        "exceed",
        "too large",
        "at most",
        "must be <=",
        "<=",
        "> ",
        "limit",
        "invalid",
    ]
    .iter()
    .any(|k| lower.contains(k));
    if !mentions_field || !mentions_violation {
        return None;
    }
    if let Some(cap) = extract_upper_bound(&lower, requested) {
        return Some(cap);
    }
    let overflow = ["too large", "exceed", "maximum", "valid range"]
        .iter()
        .any(|k| lower.contains(k));
    (overflow && requested > 4_096).then(|| (requested / 2).max(4_096))
}

/// Learns any tighter ceiling from an HTTP 400 body and returns the clamped cap for retry.
pub(crate) fn adapt_max_tokens_on_400(
    endpoint_url: &str,
    model_id: &str,
    status: StatusCode,
    error_body: &[u8],
    current_max: u64,
    adapt_retries: &mut usize,
) -> Option<u64> {
    if status != StatusCode::BAD_REQUEST || *adapt_retries >= MAX_ADAPT_RETRIES {
        return None;
    }
    let new_cap = parse_max_tokens_rejection(error_body, current_max)?;
    *adapt_retries += 1;
    record_learned_max_output_tokens(endpoint_url, model_id, new_cap);
    Some(new_cap)
}

pub(crate) enum SseAttempt {
    Ok(ActiveResponse),
    RetryNow(Bytes),
    RetryNextAttempt,
}

impl GatewayClient {
    /// Sends one streaming HTTP POST attempt with shared retry/backoff and HTTP 400 adaptation.
    pub(crate) async fn send_sse_attempt_with_adapt(
        &self,
        http_req: Request<Full<Bytes>>,
        cancel: Option<&CancelToken>,
        attempt: usize,
        max_attempts: usize,
        seed: u64,
        on_400: impl FnOnce(&[u8]) -> Result<Option<Bytes>, GatewayError>,
    ) -> Result<SseAttempt, GatewayError> {
        let active = match self.send_http_cancellable(http_req, cancel).await {
            Ok(active) => active,
            Err(err) => {
                if attempt + 1 < max_attempts && is_retryable_error(&err) {
                    let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                    sleep_with_cancel(delay, cancel).await?;
                    return Ok(SseAttempt::RetryNextAttempt);
                }
                return Err(err);
            }
        };
        if active.response.status().is_success() {
            return Ok(SseAttempt::Ok(active));
        }
        let status = active.response.status();
        let retry_after = extract_retry_after(&active.response);
        let (resp, _guard) = active.into_parts();
        let bytes = match self
            .collect_body_cancellable(resp.into_body(), cancel, MAX_ERROR_BODY_BYTES)
            .await
        {
            Ok(b) => b,
            Err(err) => {
                if attempt + 1 < max_attempts && is_retryable_error(&err) {
                    let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
                    sleep_with_cancel(delay, cancel).await?;
                    return Ok(SseAttempt::RetryNextAttempt);
                }
                return Err(err);
            }
        };
        if status == StatusCode::BAD_REQUEST
            && let Some(new_body) = on_400(&bytes)?
        {
            return Ok(SseAttempt::RetryNow(new_body));
        }
        let err = http_status_error(status, &bytes);
        if attempt + 1 < max_attempts && is_retryable_status(status) {
            let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
            sleep_with_cancel(delay, cancel).await?;
            return Ok(SseAttempt::RetryNextAttempt);
        }
        Err(err)
    }
}
