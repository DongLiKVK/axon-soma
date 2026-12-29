use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use http::header::{ACCEPT, HOST};
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1 as client_http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;

const LOCAL_DISCOVERY_TIMEOUT_MS: u64 = 800;
const MAX_LOCAL_DISCOVERY_BODY_BYTES: usize = 256 * 1024;
const MAX_DISCOVERED_MODELS: usize = 120;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::server) struct DiscoveredLocalService {
    pub provider_id: String,
    pub label: String,
    pub endpoint_url: String,
    pub api_format: String,
    pub models: Vec<String>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::server) struct LocalDiscoveryResponse {
    pub ok: bool,
    pub discovered: Vec<DiscoveredLocalService>,
}

pub(in crate::server) async fn discover_local_models() -> LocalDiscoveryResponse {
    let (ollama, lmstudio, local_8000, local_8080) = tokio::join!(
        probe_local_service(
            11434,
            "/api/tags",
            "ollama",
            "本地 Ollama",
            "http://127.0.0.1:11434/v1",
            true,
        ),
        probe_local_service(
            1234,
            "/v1/models",
            "lmstudio",
            "本地 LM Studio",
            "http://127.0.0.1:1234/v1",
            false,
        ),
        probe_local_service(
            8000,
            "/v1/models",
            "local-8000",
            "本地推理 (:8000)",
            "http://127.0.0.1:8000/v1",
            false,
        ),
        probe_local_service(
            8080,
            "/v1/models",
            "local-8080",
            "本地推理 (:8080)",
            "http://127.0.0.1:8080/v1",
            false,
        ),
    );
    let discovered = [ollama, lmstudio, local_8000, local_8080]
        .into_iter()
        .flatten()
        .collect();
    LocalDiscoveryResponse {
        ok: true,
        discovered,
    }
}

async fn probe_local_service(
    port: u16,
    path: &str,
    provider_id: &str,
    label: &str,
    endpoint_url: &str,
    is_ollama_tags: bool,
) -> Option<DiscoveredLocalService> {
    let started = Instant::now();
    let probe = timeout(Duration::from_millis(LOCAL_DISCOVERY_TIMEOUT_MS), async {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = client_http1::handshake(io).await.ok()?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(HOST, format!("127.0.0.1:{port}"))
            .header(ACCEPT, "application/json")
            .body(Full::new(Bytes::new()))
            .ok()?;
        let resp = sender.send_request(req).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let mut body = resp.into_body();
        let mut buf = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.ok()?;
            if let Ok(chunk) = frame.into_data() {
                if buf.len().saturating_add(chunk.len()) > MAX_LOCAL_DISCOVERY_BODY_BYTES {
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }
        }
        serde_json::from_slice::<serde_json::Value>(&buf).ok()
    })
    .await
    .ok()??;

    let models = extract_local_model_names(&probe, is_ollama_tags);
    let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    if is_ollama_tags {
        probe.get("models").and_then(serde_json::Value::as_array)?;
    } else if models.is_empty() {
        // Require a recognizable OpenAI-compat models array on generic ports (:8000 / :8080).
        probe.get("data").and_then(serde_json::Value::as_array)?;
    }
    Some(DiscoveredLocalService {
        provider_id: provider_id.to_string(),
        label: label.to_string(),
        endpoint_url: endpoint_url.to_string(),
        api_format: "openai_compat".to_string(),
        models,
        latency_ms,
    })
}

fn extract_local_model_names(val: &serde_json::Value, is_ollama_tags: bool) -> Vec<String> {
    let arr = if is_ollama_tags {
        val.get("models")
    } else {
        val.get("data").or_else(|| val.get("models"))
    };
    let Some(items) = arr.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let (primary, secondary) = if is_ollama_tags {
        ("name", "model")
    } else {
        ("id", "name")
    };
    fn non_empty_str<'a>(item: &'a serde_json::Value, key: &str) -> Option<&'a str> {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    for item in items {
        if let Some(trimmed) =
            non_empty_str(item, primary).or_else(|| non_empty_str(item, secondary))
            && seen.insert(trimmed.to_string())
        {
            out.push(trimmed.to_string());
            if out.len() >= MAX_DISCOVERED_MODELS {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_local_model_names_falls_back_past_null_or_blank() {
        let v = serde_json::json!({
            "models": [
                { "name": null, "model": "llama3:8b" },
                { "name": "   ", "model": "qwen3:4b" },
                { "name": 123, "model": "gemma3:4b" }
            ]
        });
        assert_eq!(
            extract_local_model_names(&v, true),
            vec!["llama3:8b", "qwen3:4b", "gemma3:4b"]
        );
    }
}
