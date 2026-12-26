use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axon_protocol::{GatewayRequest, GatewayResponse};
use serde::{Deserialize, Serialize};

use crate::{
    CancelToken, GatewayClient, GatewayConfig, GatewayError, OpenAiStreamDelta, ProviderAuth,
    RetryPolicy, is_retryable_error,
};

/// Task-intent tier for multi-model routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    /// Architecture, planning, and complex debugging.
    Planner,
    /// Daily coding and tool execution loops.
    Executor,
    /// Summaries, compaction, and lightweight search.
    Fast,
    /// Automatic disaster-recovery tier used after retryable pre-delta failures.
    Fallback,
}

/// Wire protocol used by a routed model endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
    GeminiNative,
}

/// Circuit-breaker configuration controlling failure threshold and cooldown window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    pub failure_threshold: u32,
    pub cooldown: Duration,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cooldown: Duration::from_secs(30),
        }
    }
}

/// Concrete provider endpoint bound to a [`ModelTier`].
#[derive(Debug, Clone)]
pub struct RouteTarget {
    pub route_id: String,
    pub gateway: GatewayConfig,
    pub protocol: WireProtocol,
    pub model_override: Option<String>,
    pub reasoning_effort: Option<String>,
    pub thinking_budget_tokens: Option<u64>,
    pub retry_policy: RetryPolicy,
    pub prompt_cache_key_enabled: bool,
}

impl RouteTarget {
    /// Creates a [`RouteTarget`] using the gateway's default model and retry policy.
    #[must_use]
    pub fn new(
        route_id: impl Into<String>,
        gateway: GatewayConfig,
        protocol: WireProtocol,
    ) -> Self {
        Self {
            route_id: route_id.into(),
            gateway,
            protocol,
            model_override: None,
            reasoning_effort: None,
            thinking_budget_tokens: None,
            retry_policy: RetryPolicy::default(),
            prompt_cache_key_enabled: true,
        }
    }

    /// Overrides the target model ID sent to the provider.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model_override = Some(model.into());
        self
    }

    /// Sets per-target default `reasoning_effort` (e.g. `"low"`, `"medium"`, `"high"`).
    #[must_use]
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }

    /// Sets per-target default `thinking_budget_tokens`.
    #[must_use]
    pub fn with_thinking_budget_tokens(mut self, budget: u64) -> Self {
        self.thinking_budget_tokens = Some(budget);
        self
    }

    /// Sets the per-attempt HTTP retry policy for this route.
    #[must_use]
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Enables or disables deterministic OpenAI `prompt_cache_key` emission for this route.
    #[must_use]
    pub fn with_prompt_cache_key_enabled(mut self, enabled: bool) -> Self {
        self.prompt_cache_key_enabled = enabled;
        self
    }

    /// Returns the model ID this target will request (`model_override` or `gateway.default_model`).
    #[must_use]
    pub fn effective_model(&self) -> &str {
        self.model_override
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(&self.gateway.default_model)
    }
}

/// Configuration for a single [`ModelTier`] containing prioritized targets and defaults.
#[derive(Debug, Clone)]
pub struct TierConfig {
    pub tier: ModelTier,
    pub targets: Vec<RouteTarget>,
    pub reasoning_effort: Option<String>,
    pub thinking_budget_tokens: Option<u64>,
    pub circuit_breaker: CircuitBreakerConfig,
}

impl TierConfig {
    /// Creates a [`TierConfig`] with default circuit-breaker thresholds.
    #[must_use]
    pub fn new(tier: ModelTier, targets: Vec<RouteTarget>) -> Self {
        Self {
            tier,
            targets,
            reasoning_effort: None,
            thinking_budget_tokens: None,
            circuit_breaker: CircuitBreakerConfig::default(),
        }
    }

    /// Sets tier-level default `reasoning_effort`.
    #[must_use]
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }

    /// Sets tier-level default `thinking_budget_tokens`.
    #[must_use]
    pub fn with_thinking_budget_tokens(mut self, budget: u64) -> Self {
        self.thinking_budget_tokens = Some(budget);
        self
    }

    /// Sets the circuit-breaker policy applied to targets owned by this tier.
    #[must_use]
    pub fn with_circuit_breaker(mut self, circuit_breaker: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = circuit_breaker;
        self
    }
}

/// Honest record of a skipped or failed candidate route encountered before success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverAttempt {
    pub route_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub tier: ModelTier,
    pub error: String,
    pub skipped_by_circuit_breaker: bool,
}

/// Honest routing execution metadata returned alongside a successful response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteExecutionReceipt {
    pub requested_tier: ModelTier,
    pub resolved_tier: ModelTier,
    pub route_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub protocol: WireProtocol,
    pub failover_attempts: Vec<FailoverAttempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
}

/// Completion response paired with its honest [`RouteExecutionReceipt`].
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedGatewayResponse {
    pub response: GatewayResponse,
    pub receipt: RouteExecutionReceipt,
}

/// Point-in-time snapshot of a route's circuit-breaker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitStateSnapshot {
    pub consecutive_failures: u32,
    pub is_open: bool,
    pub remaining_cooldown_ms: u64,
}

#[derive(Debug, Default)]
struct RouteCircuitState {
    consecutive_failures: u32,
    open_until: Option<Instant>,
}

/// Pure-Rust multi-tier model router with pre-delta cross-provider failover and
/// per-route circuit-breaker cooldowns.
///
/// Safety invariant: once any stream delta has been delivered to `on_event`,
/// the router strictly refuses to switch models or failover, returning the stream
/// error directly to prevent splicing partial outputs from different models.
#[derive(Clone)]
pub struct ModelTierRouter {
    tiers: BTreeMap<ModelTier, TierConfig>,
    circuits: Arc<Mutex<BTreeMap<String, RouteCircuitState>>>,
}

impl fmt::Debug for ModelTierRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelTierRouter")
            .field("tiers", &self.tiers)
            .finish_non_exhaustive()
    }
}

impl ModelTierRouter {
    /// Validates all tier configurations and builds a [`ModelTierRouter`].
    pub fn new(tiers: Vec<TierConfig>) -> Result<Self, GatewayError> {
        let mut tier_map: BTreeMap<ModelTier, TierConfig> = BTreeMap::new();
        let mut seen_route_ids: HashSet<String> = HashSet::new();

        for tc in tiers {
            if tier_map.contains_key(&tc.tier) {
                return Err(GatewayError::InvalidConfig(format!(
                    "duplicate tier configuration for {:?}",
                    tc.tier
                )));
            }
            if tc.targets.is_empty() {
                return Err(GatewayError::InvalidConfig(format!(
                    "tier {:?} must define at least one route target",
                    tc.tier
                )));
            }
            if tc.circuit_breaker.failure_threshold == 0 {
                return Err(GatewayError::InvalidConfig(format!(
                    "tier {:?} circuit_breaker.failure_threshold must be positive",
                    tc.tier
                )));
            }
            for target in &tc.targets {
                let rid = target.route_id.trim();
                if rid.is_empty() {
                    return Err(GatewayError::InvalidConfig(
                        "route_id must not be empty".to_string(),
                    ));
                }
                if !seen_route_ids.insert(rid.to_string()) {
                    return Err(GatewayError::InvalidConfig(format!(
                        "duplicate route_id '{rid}'"
                    )));
                }
                target.gateway.validate()?;
            }
            tier_map.insert(tc.tier, tc);
        }

        Ok(Self {
            tiers: tier_map,
            circuits: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    /// Returns the configuration for `tier`, if registered.
    #[must_use]
    pub fn tier_config(&self, tier: ModelTier) -> Option<&TierConfig> {
        self.tiers.get(&tier)
    }

    /// Returns the current circuit-breaker snapshot for `route_id`.
    #[must_use]
    pub fn circuit_state(&self, route_id: &str) -> CircuitStateSnapshot {
        let now = Instant::now();
        let guard = self.circuits.lock().unwrap_or_else(|p| p.into_inner());
        let Some(state) = guard.get(route_id) else {
            return CircuitStateSnapshot {
                consecutive_failures: 0,
                is_open: false,
                remaining_cooldown_ms: 0,
            };
        };
        let remaining = state
            .open_until
            .and_then(|until| until.checked_duration_since(now))
            .unwrap_or(Duration::ZERO);
        let is_open = !remaining.is_zero();
        CircuitStateSnapshot {
            consecutive_failures: state.consecutive_failures,
            is_open,
            remaining_cooldown_ms: remaining.as_millis().min(u128::from(u64::MAX)) as u64,
        }
    }

    /// Clears failure history and closes the circuit breaker for `route_id`.
    pub fn reset_circuit(&self, route_id: &str) {
        let mut guard = self.circuits.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(route_id);
    }

    /// Dispatches `req` to the requested `tier`, failing over across remaining targets and
    /// `ModelTier::Fallback` strictly on pre-delta retryable failures.
    pub async fn send_routed_stream<F>(
        &self,
        tier: ModelTier,
        req: &GatewayRequest,
        cancel: Option<&CancelToken>,
        mut on_event: F,
    ) -> Result<RoutedGatewayResponse, GatewayError>
    where
        F: FnMut(OpenAiStreamDelta<'_>) + Send,
    {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GatewayError::Cancelled);
        }

        let candidates = self.collect_candidates(tier);
        if candidates.is_empty() {
            return Err(GatewayError::InvalidConfig(format!(
                "no route targets configured for tier {tier:?} or Fallback"
            )));
        }

        let mut failover_attempts: Vec<FailoverAttempt> = Vec::new();
        let mut last_error: Option<GatewayError> = None;

        for (candidate_tier_cfg, target) in candidates {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GatewayError::Cancelled);
            }

            let effective_model = target.effective_model().to_string();
            let snapshot = self.circuit_state(&target.route_id);
            if snapshot.is_open {
                failover_attempts.push(FailoverAttempt {
                    route_id: target.route_id.clone(),
                    provider_id: target.gateway.provider_id.clone(),
                    model_id: effective_model,
                    tier: candidate_tier_cfg.tier,
                    error: format!(
                        "circuit breaker open ({}ms cooldown remaining)",
                        snapshot.remaining_cooldown_ms
                    ),
                    skipped_by_circuit_breaker: true,
                });
                continue;
            }

            let mut routed_req = req.clone();
            routed_req.model = effective_model.clone();
            routed_req.plan.model_id = effective_model.clone();
            routed_req.plan.provider_id = target.gateway.provider_id.clone();

            let reasoning_effort = req
                .reasoning_effort
                .clone()
                .or_else(|| target.reasoning_effort.clone())
                .or_else(|| candidate_tier_cfg.reasoning_effort.clone());
            let thinking_budget_tokens = req
                .thinking_budget_tokens
                .or(target.thinking_budget_tokens)
                .or(candidate_tier_cfg.thinking_budget_tokens);
            routed_req.reasoning_effort = reasoning_effort.clone();
            routed_req.thinking_budget_tokens = thinking_budget_tokens;

            let client = GatewayClient::new(target.gateway.clone())?
                .with_retry_policy(target.retry_policy.clone())
                .with_prompt_cache_key_enabled(target.prompt_cache_key_enabled);

            let mut emitted_any_delta = false;
            let result = match target.protocol {
                WireProtocol::OpenAiChat => {
                    client
                        .send_openai_chat_stream_cancellable(&routed_req, cancel, |ev| {
                            emitted_any_delta = true;
                            on_event(ev);
                        })
                        .await
                }
                WireProtocol::OpenAiResponses => {
                    client
                        .send_openai_responses_stream_cancellable(&routed_req, cancel, |ev| {
                            emitted_any_delta = true;
                            on_event(ev);
                        })
                        .await
                }
                WireProtocol::AnthropicMessages => {
                    client
                        .send_anthropic_messages_stream_cancellable(&routed_req, cancel, |ev| {
                            emitted_any_delta = true;
                            on_event(ev);
                        })
                        .await
                }
                WireProtocol::GeminiNative => {
                    client
                        .send_gemini_stream_cancellable(&routed_req, cancel, |ev| {
                            emitted_any_delta = true;
                            on_event(ev);
                        })
                        .await
                }
            };

            match result {
                Ok(response) => {
                    self.record_success(&target.route_id);
                    return Ok(RoutedGatewayResponse {
                        response,
                        receipt: RouteExecutionReceipt {
                            requested_tier: tier,
                            resolved_tier: candidate_tier_cfg.tier,
                            route_id: target.route_id.clone(),
                            provider_id: target.gateway.provider_id.clone(),
                            model_id: effective_model,
                            protocol: target.protocol,
                            failover_attempts,
                            reasoning_effort,
                            thinking_budget_tokens,
                        },
                    });
                }
                Err(err) => {
                    // IRON RULE: never switch models or failover after any delta has been emitted.
                    if emitted_any_delta {
                        return Err(redact_gateway_error(err, &target.gateway.auth));
                    }
                    if matches!(err, GatewayError::Cancelled) {
                        return Err(err);
                    }
                    if !is_retryable_error(&err) {
                        return Err(redact_gateway_error(err, &target.gateway.auth));
                    }

                    let redacted_err = redact_gateway_error(err, &target.gateway.auth);
                    self.record_failure(&target.route_id, candidate_tier_cfg.circuit_breaker);
                    failover_attempts.push(FailoverAttempt {
                        route_id: target.route_id.clone(),
                        provider_id: target.gateway.provider_id.clone(),
                        model_id: effective_model,
                        tier: candidate_tier_cfg.tier,
                        error: redacted_err.to_string(),
                        skipped_by_circuit_breaker: false,
                    });
                    last_error = Some(redacted_err);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            GatewayError::Transport(format!(
                "all route candidates for tier {tier:?} skipped by open circuit breakers ({} attempt(s))",
                failover_attempts.len()
            ))
        }))
    }

    fn collect_candidates(&self, requested: ModelTier) -> Vec<(&TierConfig, &RouteTarget)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        if let Some(cfg) = self.tiers.get(&requested) {
            for target in &cfg.targets {
                if seen.insert(target.route_id.as_str()) {
                    out.push((cfg, target));
                }
            }
        }
        if requested != ModelTier::Fallback
            && let Some(fallback_cfg) = self.tiers.get(&ModelTier::Fallback)
        {
            for target in &fallback_cfg.targets {
                if seen.insert(target.route_id.as_str()) {
                    out.push((fallback_cfg, target));
                }
            }
        }
        out
    }

    fn record_success(&self, route_id: &str) {
        let mut guard = self.circuits.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(route_id);
    }

    fn record_failure(&self, route_id: &str, cfg: CircuitBreakerConfig) {
        let now = Instant::now();
        let mut guard = self.circuits.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.entry(route_id.to_string()).or_default();
        if let Some(until) = entry.open_until
            && now >= until
        {
            // Cooldown elapsed; this new failure starts a fresh failure count.
            entry.consecutive_failures = 0;
            entry.open_until = None;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= cfg.failure_threshold {
            entry.open_until = Some(now + cfg.cooldown);
        }
    }
}

fn redact_secret(text: &str, auth: &ProviderAuth) -> String {
    if let ProviderAuth::Bearer(token) = auth {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return text.replace(trimmed, "[REDACTED]");
        }
    }
    text.to_string()
}

fn redact_gateway_error(err: GatewayError, auth: &ProviderAuth) -> GatewayError {
    match err {
        GatewayError::InvalidConfig(s) => GatewayError::InvalidConfig(redact_secret(&s, auth)),
        GatewayError::Budget(s) => GatewayError::Budget(redact_secret(&s, auth)),
        GatewayError::Transport(s) => GatewayError::Transport(redact_secret(&s, auth)),
        GatewayError::Tls(s) => GatewayError::Tls(redact_secret(&s, auth)),
        GatewayError::HttpStatus { status, body } => GatewayError::HttpStatus {
            status,
            body: redact_secret(&body, auth),
        },
        GatewayError::Decode(s) => GatewayError::Decode(redact_secret(&s, auth)),
        other => other,
    }
}
