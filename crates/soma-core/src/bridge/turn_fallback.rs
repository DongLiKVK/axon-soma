//! Pre-delta routing fallback eligibility and non-escalating cost guard helpers.

use axon_budget::ModelPricingCatalog;
use axon_gateway::{GatewayError, RouteTarget};

pub(super) struct FallbackTriggerInfo {
    pub(super) requested_tier: String,
    pub(super) primary_provider_id: String,
    pub(super) primary_model_id: String,
    pub(super) route_id: String,
    pub(super) provider_id: String,
    pub(super) model_id: String,
    pub(super) provenance: axon_protocol::UsageProvenance,
    pub(super) reason: String,
}

pub(super) struct FallbackBlockedInfo {
    pub(super) requested_tier: String,
    pub(super) primary_provider_id: String,
    pub(super) primary_model_id: String,
    pub(super) reason: String,
}

pub(super) fn is_pre_delta_fallback_eligible(err: &GatewayError, any_delta_emitted: bool) -> bool {
    if any_delta_emitted {
        return false;
    }
    match err {
        GatewayError::Transport(_) => true,
        GatewayError::HttpStatus { status, .. } => (500..=599).contains(status),
        GatewayError::InvalidConfig(_)
        | GatewayError::Protocol(_)
        | GatewayError::Budget(_)
        | GatewayError::Observability(_)
        | GatewayError::Tls(_)
        | GatewayError::Decode(_)
        | GatewayError::Cancelled => false,
    }
}

pub(super) fn is_free_or_local_model(
    provider_id: &str,
    model_id: &str,
    endpoint_url: &str,
    catalog: &ModelPricingCatalog,
) -> bool {
    if let Some(entry) = catalog.lookup(model_id) {
        return entry.input_per_1m == 0.0 && entry.output_per_1m == 0.0;
    }
    let prov_low = provider_id.trim().to_ascii_lowercase();
    let model_low = model_id.trim().to_ascii_lowercase();
    if prov_low.contains("paid") || model_low.contains("paid") {
        return false;
    }
    let free_markers = [
        "free",
        "free_pool",
        "local",
        "ollama",
        "lan-",
        "lan_",
        "lmstudio",
        "zero-cost",
        "zero_cost",
    ];
    if free_markers
        .iter()
        .any(|m| prov_low.contains(m) || model_low.contains(m))
    {
        return true;
    }
    if let Ok(parsed) = url::Url::parse(endpoint_url.trim())
        && matches!(
            parsed.host_str(),
            Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
        )
    {
        return true;
    }
    false
}

fn target_is_paid(target: &RouteTarget, catalog: &ModelPricingCatalog) -> bool {
    let model = target.effective_model();
    if let Some(entry) = catalog.lookup(model)
        && (entry.input_per_1m > 0.0 || entry.output_per_1m > 0.0)
    {
        return true;
    }
    let rid = target.route_id.trim().to_ascii_lowercase();
    let prov = target.gateway.provider_id.trim().to_ascii_lowercase();
    rid.contains("paid")
        || rid.contains("premium")
        || prov.contains("paid")
        || prov.contains("premium")
}

pub(super) fn filter_non_escalating_fallback_targets(
    primary_is_free: bool,
    targets: &[RouteTarget],
    catalog: &ModelPricingCatalog,
) -> (Vec<RouteTarget>, usize) {
    if !primary_is_free {
        return (targets.to_vec(), 0);
    }
    let mut allowed = Vec::new();
    let mut blocked = 0usize;
    for target in targets {
        if target_is_paid(target, catalog) {
            blocked += 1;
        } else {
            allowed.push(target.clone());
        }
    }
    (allowed, blocked)
}
