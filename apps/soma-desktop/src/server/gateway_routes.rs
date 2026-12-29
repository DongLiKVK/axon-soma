use std::sync::Arc;

use axon_protocol::{ConfigureGatewayRequest, GatewayApiFormat, TestGatewayRequest};
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;

use crate::{DesktopBackend, DesktopError, WINDOW_EVENT_MAX_BODY_BYTES};

use super::proxy::post_upstream_json;
use super::secret_vault;
use super::{DesktopBody, DesktopState, error_response, json_response, read_body_with_limit};

#[derive(serde::Deserialize)]
struct DesktopGatewayActionRequest {
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    endpoint_url: Option<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    api_format: GatewayApiFormat,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    save_to_vault: bool,
    #[serde(default)]
    use_vault: bool,
    #[serde(default)]
    vault_key_id: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn resolve_effective_api_key(
    state: &DesktopState,
    provided_key: Option<String>,
    use_vault: bool,
    vault_key_id: Option<String>,
) -> Result<Option<String>, DesktopError> {
    if let Some(key) = provided_key {
        return Ok(Some(key));
    }
    if !use_vault {
        return Ok(None);
    }
    let Some(vid) = vault_key_id else {
        return Err(DesktopError::InvalidRequest(
            "provider_id is required to load key from vault".to_string(),
        ));
    };
    let vp = state.vault_path.clone();
    tokio::task::spawn_blocking(move || secret_vault::load_secret(&vp, &vid))
        .await
        .map_err(|_| DesktopError::Io("vault load task failed".to_string()))?
}

pub(super) async fn handle_vault_delete(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let body = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let parsed: secret_vault::VaultDeleteRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid vault delete request: {err}"
            )));
        }
    };
    let vault_path = state.vault_path.clone();
    let provider_id = parsed.provider_id.trim().to_string();
    let pid_for_resp = provider_id.clone();
    match tokio::task::spawn_blocking(move || {
        secret_vault::delete_secret(&vault_path, &provider_id)
    })
    .await
    {
        Ok(Ok(saved_providers)) => json_response(
            StatusCode::OK,
            &secret_vault::VaultDeleteResponse {
                ok: true,
                provider_id: pid_for_resp,
                saved_providers,
            },
        ),
        Ok(Err(err)) => error_response(err),
        Err(_) => error_response(DesktopError::Io("vault delete task failed".to_string())),
    }
}

pub(super) async fn handle_desktop_gateway_activate(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let body = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let payload: DesktopGatewayActionRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid gateway activate request: {err}"
            )));
        }
    };
    let provider_id = non_empty_trimmed(payload.provider_id.as_deref());
    let vault_key_id =
        non_empty_trimmed(payload.vault_key_id.as_deref()).or_else(|| provider_id.clone());
    let provided_key = non_empty_trimmed(payload.api_key.as_deref());

    let key_to_save = if payload.save_to_vault {
        if provided_key.is_some() && vault_key_id.is_none() {
            return error_response(DesktopError::InvalidRequest(
                "provider_id is required to save key to vault".to_string(),
            ));
        }
        provided_key.clone()
    } else {
        None
    };

    let effective_key = match resolve_effective_api_key(
        &state,
        provided_key,
        payload.use_vault,
        vault_key_id.clone(),
    )
    .await
    {
        Ok(key) => key,
        Err(err) => return error_response(err),
    };

    let cfg_req = ConfigureGatewayRequest {
        clear: false,
        provider_id,
        endpoint_url: non_empty_trimmed(payload.endpoint_url.as_deref()),
        default_model: non_empty_trimmed(payload.default_model.as_deref()),
        api_format: payload.api_format,
        api_key: effective_key,
        api_key_env: non_empty_trimmed(payload.api_key_env.as_deref()),
        timeout_ms: payload.timeout_ms,
        ..Default::default()
    };

    let gateway_json = match &state.backend {
        #[cfg(feature = "embedded-bridge")]
        DesktopBackend::Embedded(bridge) => match bridge.configure_gateway(cfg_req) {
            Ok(view) => serde_json::to_value(view).unwrap_or_else(|_| serde_json::json!({})),
            Err(err) => return error_response(DesktopError::from(err)),
        },
        DesktopBackend::Attached { bridge_url } => {
            let upstream_payload = match serde_json::to_value(&cfg_req) {
                Ok(v) => v,
                Err(err) => return error_response(DesktopError::InvalidRequest(err.to_string())),
            };
            match post_upstream_json(bridge_url, "/v1/gateway", &upstream_payload, 10_000).await {
                Ok((status, bytes)) if status.is_success() => {
                    match serde_json::from_slice::<serde_json::Value>(&bytes) {
                        Ok(val) => val,
                        Err(_) => {
                            return error_response(DesktopError::Upstream(
                                "invalid JSON response from gateway".to_string(),
                            ));
                        }
                    }
                }
                Ok((status, bytes)) => {
                    let msg = serde_json::from_slice::<serde_json::Value>(&bytes)
                        .ok()
                        .and_then(|v| {
                            v.get("error")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| format!("upstream returned HTTP {}", status.as_u16()));
                    if status.is_client_error() {
                        return json_response(
                            status,
                            &serde_json::json!({ "ok": false, "error": msg }),
                        );
                    }
                    return error_response(DesktopError::Upstream(msg));
                }
                Err(err) => return error_response(err),
            }
        }
    };

    let mut vault_saved = false;
    let mut saved_providers = None;
    if let (Some(vid), Some(key_clone)) = (vault_key_id, key_to_save) {
        let vp = state.vault_path.clone();
        match tokio::task::spawn_blocking(move || secret_vault::save_secret(&vp, &vid, &key_clone))
            .await
        {
            Ok(Ok(list)) => {
                vault_saved = true;
                saved_providers = Some(list);
            }
            Ok(Err(err)) => return error_response(err),
            Err(_) => {
                return error_response(DesktopError::Io("vault save task failed".to_string()));
            }
        }
    }

    let final_saved_providers = match saved_providers {
        Some(list) => list,
        None => {
            let vp = state.vault_path.clone();
            tokio::task::spawn_blocking(move || secret_vault::list_saved_providers(&vp))
                .await
                .unwrap_or_default()
        }
    };

    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "ok": true,
            "gateway": gateway_json,
            "vault_saved": vault_saved,
            "saved_providers": final_saved_providers,
        }),
    )
}

pub(super) async fn handle_desktop_gateway_test(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let body = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let payload: DesktopGatewayActionRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid gateway test request: {err}"
            )));
        }
    };
    let provider_id = non_empty_trimmed(payload.provider_id.as_deref());
    let vault_key_id =
        non_empty_trimmed(payload.vault_key_id.as_deref()).or_else(|| provider_id.clone());
    let provided_key = non_empty_trimmed(payload.api_key.as_deref());

    let effective_key = match resolve_effective_api_key(
        &state,
        provided_key,
        payload.use_vault,
        vault_key_id,
    )
    .await
    {
        Ok(key) => key,
        Err(err) => return error_response(err),
    };

    let test_req = TestGatewayRequest {
        provider_id,
        endpoint_url: non_empty_trimmed(payload.endpoint_url.as_deref()),
        default_model: non_empty_trimmed(payload.default_model.as_deref()),
        api_format: payload.api_format,
        api_key: effective_key,
        api_key_env: non_empty_trimmed(payload.api_key_env.as_deref()),
        timeout_ms: payload.timeout_ms,
    };

    match &state.backend {
        #[cfg(feature = "embedded-bridge")]
        DesktopBackend::Embedded(bridge) => match bridge.test_gateway_connection(test_req).await {
            Ok(res) => json_response(StatusCode::OK, &res),
            Err(err) => error_response(DesktopError::from(err)),
        },
        DesktopBackend::Attached { bridge_url } => {
            let upstream_payload = match serde_json::to_value(&test_req) {
                Ok(v) => v,
                Err(err) => return error_response(DesktopError::InvalidRequest(err.to_string())),
            };
            match post_upstream_json(bridge_url, "/v1/gateway/test", &upstream_payload, 16_000)
                .await
            {
                Ok((status, bytes)) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Ok(val) => json_response(status, &val),
                    Err(_) => error_response(DesktopError::Upstream(format!(
                        "invalid JSON from upstream gateway test (HTTP {})",
                        status.as_u16()
                    ))),
                },
                Err(err) => error_response(err),
            }
        }
    }
}
