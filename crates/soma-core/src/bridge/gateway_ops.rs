//! Gateway management methods extracted from `bridge/mod.rs` (W4-B3).

use axon_gateway::{
    ConnectivityProbeResult, GatewayClient, GatewayConfig, ProviderAuth, RetryPolicy,
};
use axon_protocol::UsageProvenance;

use super::SessionBridge;
use crate::{
    ConfigureGatewayRequest, GatewayApiFormat, GatewayStatusView, SomaError, TestGatewayRequest,
};

#[derive(Debug, Clone)]
pub(crate) struct RuntimeGateway {
    pub(super) client: GatewayClient,
    pub(super) api_format: GatewayApiFormat,
    pub(super) reasoning_effort: Option<String>,
    pub(super) thinking_budget_tokens: Option<u64>,
}

impl RuntimeGateway {
    pub(super) fn status_view(&self) -> GatewayStatusView {
        let cfg = self.client.config();
        GatewayStatusView {
            configured: true,
            provider_id: Some(cfg.provider_id.clone()),
            endpoint_url: Some(cfg.endpoint_url.clone()),
            default_model: Some(cfg.default_model.clone()),
            api_format: Some(self.api_format),
            has_auth: !matches!(cfg.auth, ProviderAuth::None),
            expected_provenance: Some(cfg.expected_provenance),
            reasoning_effort: self.reasoning_effort.clone(),
            thinking_budget_tokens: self.thinking_budget_tokens,
        }
    }
}

/// Resolves runtime gateway authentication from either an explicit in-memory API key
/// or a validated environment variable name (`api_key_env`).
pub(super) fn resolve_gateway_auth_input(
    api_key: Option<&str>,
    api_key_env: Option<&str>,
) -> Result<ProviderAuth, SomaError> {
    if let Some(key) = api_key
        && !key.trim().is_empty()
    {
        return Ok(ProviderAuth::Bearer(key.trim().to_string()));
    }
    if let Some(env_name) = api_key_env.map(str::trim).filter(|s| !s.is_empty()) {
        crate::config::validate_api_key_env_name(env_name)?;
        if let Ok(secret) = std::env::var(env_name)
            && !secret.trim().is_empty()
        {
            return Ok(ProviderAuth::Bearer(secret.trim().to_string()));
        }
    }
    Ok(ProviderAuth::None)
}

impl SessionBridge {
    /// Returns the redacted status of the active in-memory LLM gateway.
    #[must_use]
    pub fn gateway_status(&self) -> GatewayStatusView {
        self.gateway.read().as_ref().map_or(
            GatewayStatusView {
                configured: false,
                provider_id: None,
                endpoint_url: None,
                default_model: None,
                api_format: None,
                has_auth: false,
                expected_provenance: None,
                reasoning_effort: None,
                thinking_budget_tokens: None,
            },
            RuntimeGateway::status_view,
        )
    }

    /// Configures or clears the in-memory runtime LLM gateway without persisting credentials.
    pub fn configure_gateway(
        &self,
        req: ConfigureGatewayRequest,
    ) -> Result<GatewayStatusView, SomaError> {
        if req.clear {
            *self.gateway.write() = None;
            return Ok(self.gateway_status());
        }

        let provider_id = req
            .provider_id
            .ok_or_else(|| SomaError::InvalidRequest("provider_id is required".to_string()))?;
        let endpoint_url = req
            .endpoint_url
            .ok_or_else(|| SomaError::InvalidRequest("endpoint_url is required".to_string()))?;
        let default_model = req
            .default_model
            .ok_or_else(|| SomaError::InvalidRequest("default_model is required".to_string()))?;
        let auth = resolve_gateway_auth_input(req.api_key.as_deref(), req.api_key_env.as_deref())?;
        let cfg = GatewayConfig {
            provider_id,
            endpoint_url,
            default_model,
            auth,
            timeout_ms: req.timeout_ms.unwrap_or(60_000),
            expected_provenance: req
                .expected_provenance
                .unwrap_or(UsageProvenance::RealProviderReceipt),
        };
        let client = GatewayClient::new(cfg)?;
        let runtime = RuntimeGateway {
            client,
            api_format: req.api_format,
            reasoning_effort: req.reasoning_effort,
            thinking_budget_tokens: req.thinking_budget_tokens,
        };
        let view = runtime.status_view();
        *self.gateway.write() = Some(runtime);
        Ok(view)
    }

    /// Performs a single non-retried connectivity and authentication probe against a candidate
    /// or currently configured LLM gateway without mutating runtime state or persisting secrets.
    pub async fn test_gateway_connection(
        &self,
        req: TestGatewayRequest,
    ) -> Result<ConnectivityProbeResult, SomaError> {
        let current = self.gateway_status();
        let provider_id = req
            .provider_id
            .or(current.provider_id)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "custom".to_string());
        let endpoint_url = req
            .endpoint_url
            .or(current.endpoint_url)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| SomaError::InvalidRequest("endpoint_url is required".to_string()))?;
        let default_model = req
            .default_model
            .or(current.default_model)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "default".to_string());

        let auth = resolve_gateway_auth_input(req.api_key.as_deref(), req.api_key_env.as_deref())?;
        let api_format_str = match req.api_format {
            GatewayApiFormat::OpenaiCompat => "openai_compat",
            GatewayApiFormat::AnthropicMessages => "anthropic_messages",
            GatewayApiFormat::OpenaiResponses => "openai_responses",
            GatewayApiFormat::GeminiNative => "gemini_native",
            GatewayApiFormat::AxonProtocol => "axon_protocol",
        };
        let cfg = GatewayConfig {
            provider_id,
            endpoint_url,
            default_model,
            auth,
            timeout_ms: req.timeout_ms.unwrap_or(8_000).clamp(1_000, 15_000),
            expected_provenance: UsageProvenance::RealProviderReceipt,
        };
        let client = GatewayClient::new(cfg)?.with_retry_policy(RetryPolicy::disabled());
        Ok(client.probe_connectivity(api_format_str).await)
    }
}
