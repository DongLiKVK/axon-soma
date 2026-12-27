//! Connectivity probe helpers extracted from `transport.rs` (W4-B2).

use std::time::Instant;

use http::header::{ACCEPT, AUTHORIZATION, HOST, HeaderName, HeaderValue};
use http::{Method, Request};
use http_body_util::Full;
use hyper::body::Bytes;
use url::Url;

use crate::ProviderAuth;
use crate::transport::{GatewayClient, format_host_header};

/// Result of a single non-retried gateway connectivity and authentication probe.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConnectivityProbeResult {
    pub ok: bool,
    pub reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_endpoint: Option<String>,
    pub message: String,
}

const MAX_PROBE_BODY_BYTES: usize = 512 * 1024;
const MAX_PROBE_MODELS: usize = 300;

fn probe_error(started: Instant, message: String) -> ConnectivityProbeResult {
    ConnectivityProbeResult {
        ok: false,
        reachable: false,
        status: None,
        latency_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        model_count: None,
        models: Vec::new(),
        suggested_endpoint: None,
        message,
    }
}

pub(crate) async fn probe_connectivity_impl(
    client: &GatewayClient,
    api_format: &str,
) -> ConnectivityProbeResult {
    let started = Instant::now();
    let format_norm = api_format.trim().to_ascii_lowercase();
    let base_path = client.base_url.path().trim_end_matches('/');

    let suffix = match format_norm.as_str() {
        "anthropic_messages" => {
            if base_path.ends_with("/v1") {
                "/models"
            } else {
                "/v1/models"
            }
        }
        "gemini_native" => {
            if base_path.ends_with("/v1beta") {
                "/models"
            } else {
                "/v1beta/models"
            }
        }
        _ => {
            if base_path.ends_with("/v1") || base_path.ends_with("/openai") {
                "/models"
            } else {
                "/v1/models"
            }
        }
    };

    let url = match client.endpoint_url(suffix, None) {
        Ok(u) => u,
        Err(err) => return probe_error(started, format!("端点 URL 无效：{err}")),
    };

    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    let host_header = match format_host_header(&url) {
        Ok(h) => h,
        Err(err) => return probe_error(started, format!("端点主机名无效：{err}")),
    };

    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(path_and_query)
        .header(HOST, host_header)
        .header(ACCEPT, "application/json");

    if let ProviderAuth::Bearer(token) = &client.config.auth {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            let auth_res = match format_norm.as_str() {
                "anthropic_messages" => HeaderValue::from_str(trimmed)
                    .map(|val| (HeaderName::from_static("x-api-key"), val)),
                "gemini_native" => HeaderValue::from_str(trimmed)
                    .map(|val| (HeaderName::from_static("x-goog-api-key"), val)),
                _ => HeaderValue::from_str(&format!("Bearer {trimmed}"))
                    .map(|val| (AUTHORIZATION, val)),
            };
            match auth_res {
                Ok((hdr, val)) => {
                    builder = builder.header(hdr, val);
                }
                Err(_) => {
                    return probe_error(
                        started,
                        "API Key 含有非法 HTTP 头字符，请检查后重试".to_string(),
                    );
                }
            }
        }
    }

    if format_norm == "anthropic_messages" {
        builder = builder.header(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static("2023-06-01"),
        );
    }

    let http_req = match builder.body(Full::new(Bytes::new())) {
        Ok(req) => req,
        Err(err) => return probe_error(started, format!("构造探测请求失败：{err}")),
    };

    let (resp, _conn_guard) = match client.execute_http_guarded(http_req).await {
        Ok(active) => active.into_parts(),
        Err(err) => {
            let mut msg = err.to_string();
            if let ProviderAuth::Bearer(token) = &client.config.auth {
                let trimmed = token.trim();
                if !trimmed.is_empty() {
                    msg = msg.replace(trimmed, "[REDACTED]");
                }
            }
            return probe_error(started, format!("无法连接到端点：{msg}"));
        }
    };

    let status = resp.status();
    let code = status.as_u16();
    let bytes = client
        .collect_body_cancellable(resp.into_body(), None, MAX_PROBE_BODY_BYTES)
        .await
        .unwrap_or_default();
    let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    if status.is_success() {
        let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
        let models = parsed.as_ref().map(extract_model_ids).unwrap_or_default();
        let raw_array_len = parsed.as_ref().and_then(|val| {
            val.get("data")
                .or_else(|| val.get("models"))
                .and_then(serde_json::Value::as_array)
                .map(Vec::len)
        });
        let model_count = if !models.is_empty() {
            Some(raw_array_len.unwrap_or(models.len()).max(models.len()))
        } else {
            raw_array_len
        };
        let message = match model_count {
            Some(n) => format!("连接成功（发现 {n} 个可用模型，{latency_ms}ms）"),
            None => format!("连接成功（{latency_ms}ms）"),
        };
        ConnectivityProbeResult {
            ok: true,
            reachable: true,
            status: Some(code),
            latency_ms,
            model_count,
            models,
            suggested_endpoint: None,
            message,
        }
    } else if matches!(code, 401 | 403) {
        ConnectivityProbeResult {
            ok: false,
            reachable: true,
            status: Some(code),
            latency_ms,
            model_count: None,
            models: Vec::new(),
            suggested_endpoint: None,
            message: format!("端点可达，但鉴权失败（HTTP {code}），请检查 API Key"),
        }
    } else if matches!(code, 404 | 405) {
        let suggested_endpoint = suggest_v1_endpoint(&client.base_url, &format_norm);
        let message = if suggested_endpoint.is_some() {
            format!(
                "端点可达（HTTP {code}），该网关可能未开放 /models 接口（端点可能缺少 /v1，可尝试补全）"
            )
        } else {
            format!(
                "端点可达（HTTP {code}），该网关可能未开放 /models 接口，可直接保存后发消息验证"
            )
        };
        ConnectivityProbeResult {
            ok: false,
            reachable: true,
            status: Some(code),
            latency_ms,
            model_count: None,
            models: Vec::new(),
            suggested_endpoint,
            message,
        }
    } else {
        ConnectivityProbeResult {
            ok: false,
            reachable: true,
            status: Some(code),
            latency_ms,
            model_count: None,
            models: Vec::new(),
            suggested_endpoint: None,
            message: format!("端点返回 HTTP {code}"),
        }
    }
}

fn extract_model_ids(val: &serde_json::Value) -> Vec<String> {
    let Some(arr) = val
        .get("data")
        .or_else(|| val.get("models"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for item in arr {
        let raw = item
            .get("id")
            .or_else(|| item.get("name"))
            .and_then(serde_json::Value::as_str);
        let Some(raw) = raw else {
            continue;
        };
        let cleaned = raw
            .trim()
            .strip_prefix("models/")
            .unwrap_or_else(|| raw.trim());
        if cleaned.is_empty() {
            continue;
        }
        if seen.insert(cleaned.to_string()) {
            out.push(cleaned.to_string());
            if out.len() >= MAX_PROBE_MODELS {
                break;
            }
        }
    }
    out
}

fn suggest_v1_endpoint(base_url: &Url, format_norm: &str) -> Option<String> {
    if !matches!(format_norm, "openai_compat" | "openai_responses") {
        return None;
    }
    let path = base_url.path().trim_end_matches('/');
    if path.ends_with("/v1") || path.ends_with("/openai") {
        return None;
    }
    let mut suggested = base_url.clone();
    suggested.set_path(&format!("{path}/v1"));
    suggested.set_query(None);
    Some(suggested.as_str().trim_end_matches('/').to_string())
}
