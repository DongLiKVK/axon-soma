use std::fmt;

use serde::{Deserialize, Serialize};

use crate::engine::FREE_POOL_COST_TIER;

/// Routing policy for the HarnessTax subagent cost brake.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRoutingPolicy {
    /// Default: keep single tasks on the lead agent; allow subagents only for explicit parallel fan-out.
    #[default]
    SingleAgentFirst,
    /// Hard-disable all subagent delegation regardless of task count.
    SingleAgentOnly,
}

/// Configuration thresholds for [`SubagentBudgetGuard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentBudgetConfig {
    pub policy: SubagentRoutingPolicy,
    pub min_parallel_tasks: usize,
    pub max_concurrent_slots: usize,
    pub max_tokens_per_task: u64,
    pub max_cost_micros_per_task: u64,
    pub max_cumulative_tokens: u64,
    pub max_cumulative_cost_micros: u64,
    pub max_consecutive_failures: u32,
    pub default_cost_tier: String,
    pub allow_paid_tier_with_approval: bool,
}

impl Default for SubagentBudgetConfig {
    fn default() -> Self {
        Self {
            policy: SubagentRoutingPolicy::SingleAgentFirst,
            min_parallel_tasks: 2,
            max_concurrent_slots: 4,
            max_tokens_per_task: 32_000,
            max_cost_micros_per_task: 50_000,
            max_cumulative_tokens: 128_000,
            max_cumulative_cost_micros: 250_000,
            max_consecutive_failures: 2,
            default_cost_tier: FREE_POOL_COST_TIER.to_string(),
            allow_paid_tier_with_approval: false,
        }
    }
}

/// Proposal evaluated before dispatching subagent work to `axon-rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentDispatchProposal {
    pub parallel_task_count: usize,
    pub explicit_parallel: bool,
    pub estimated_tokens_per_task: u64,
    pub estimated_cost_micros_per_task: u64,
    pub requested_cost_tier: String,
    pub explicit_paid_approval: bool,
    pub available_pool_slots: usize,
    pub required_slots: usize,
}

impl Default for SubagentDispatchProposal {
    fn default() -> Self {
        Self {
            parallel_task_count: 1,
            explicit_parallel: false,
            estimated_tokens_per_task: 0,
            estimated_cost_micros_per_task: 0,
            requested_cost_tier: FREE_POOL_COST_TIER.to_string(),
            explicit_paid_approval: false,
            available_pool_slots: 0,
            required_slots: 0,
        }
    }
}

/// Structured reason explaining why the HarnessTax brake fell back to single-agent execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum BrakeReason {
    SingleAgentOnlyPolicy,
    SingleAgentFirstRequired {
        parallel_task_count: usize,
        min_required: usize,
        explicit_parallel: bool,
    },
    TaskTokenBudgetExceeded {
        estimated_tokens: u64,
        max_tokens_per_task: u64,
    },
    TaskCostBudgetExceeded {
        estimated_cost_micros: u64,
        max_cost_micros_per_task: u64,
    },
    CumulativeTokenLimitExceeded {
        spent_tokens: u64,
        projected_tokens: u64,
        max_cumulative_tokens: u64,
    },
    CumulativeCostLimitExceeded {
        spent_cost_micros: u64,
        projected_cost_micros: u64,
        max_cumulative_cost_micros: u64,
    },
    InsufficientConcurrencySlots {
        requested_slots: usize,
        active_slots: usize,
        max_concurrent_slots: usize,
        available_pool_slots: usize,
    },
    PaidTierEscalationForbidden {
        requested_tier: String,
        allowed_tier: String,
    },
    ConsecutiveFailuresTripped {
        consecutive_failures: u32,
        threshold: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_error: Option<String>,
    },
    CostCircuitTripped {
        spent_tokens: u64,
        spent_cost_micros: u64,
        max_cumulative_tokens: u64,
        max_cumulative_cost_micros: u64,
    },
}

impl fmt::Display for BrakeReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SingleAgentOnlyPolicy => {
                write!(
                    f,
                    "subagent delegation disabled by single_agent_only policy"
                )
            }
            Self::SingleAgentFirstRequired {
                parallel_task_count,
                min_required,
                explicit_parallel,
            } => write!(
                f,
                "single_agent_first blocked dispatch (explicit_parallel={explicit_parallel}, parallel_task_count={parallel_task_count}, min_required={min_required})"
            ),
            Self::TaskTokenBudgetExceeded {
                estimated_tokens,
                max_tokens_per_task,
            } => write!(
                f,
                "per-task token estimate {estimated_tokens} exceeds limit {max_tokens_per_task}"
            ),
            Self::TaskCostBudgetExceeded {
                estimated_cost_micros,
                max_cost_micros_per_task,
            } => write!(
                f,
                "per-task cost estimate {estimated_cost_micros} micros exceeds limit {max_cost_micros_per_task}"
            ),
            Self::CumulativeTokenLimitExceeded {
                spent_tokens,
                projected_tokens,
                max_cumulative_tokens,
            } => write!(
                f,
                "projected cumulative tokens {projected_tokens} (spent={spent_tokens}) exceeds limit {max_cumulative_tokens}"
            ),
            Self::CumulativeCostLimitExceeded {
                spent_cost_micros,
                projected_cost_micros,
                max_cumulative_cost_micros,
            } => write!(
                f,
                "projected cumulative cost {projected_cost_micros} micros (spent={spent_cost_micros}) exceeds limit {max_cumulative_cost_micros}"
            ),
            Self::InsufficientConcurrencySlots {
                requested_slots,
                active_slots,
                max_concurrent_slots,
                available_pool_slots,
            } => write!(
                f,
                "insufficient concurrency slots (requested={requested_slots}, active={active_slots}, max={max_concurrent_slots}, available_pool={available_pool_slots})"
            ),
            Self::PaidTierEscalationForbidden {
                requested_tier,
                allowed_tier,
            } => write!(
                f,
                "silent paid-tier escalation forbidden (requested='{requested_tier}', allowed='{allowed_tier}')"
            ),
            Self::ConsecutiveFailuresTripped {
                consecutive_failures,
                threshold,
                last_error,
            } => match last_error {
                Some(err) => write!(
                    f,
                    "circuit breaker tripped after {consecutive_failures}/{threshold} consecutive failures: {err}"
                ),
                None => write!(
                    f,
                    "circuit breaker tripped after {consecutive_failures}/{threshold} consecutive failures"
                ),
            },
            Self::CostCircuitTripped {
                spent_tokens,
                spent_cost_micros,
                max_cumulative_tokens,
                max_cumulative_cost_micros,
            } => write!(
                f,
                "cost circuit breaker tripped (spent_tokens={spent_tokens}/{max_cumulative_tokens}, spent_cost_micros={spent_cost_micros}/{max_cumulative_cost_micros})"
            ),
        }
    }
}

/// Gate verdict produced by [`SubagentBudgetGuard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum SubagentGateDecision {
    Allow {
        granted_slots: usize,
        cost_tier: String,
    },
    FallbackSingleAgent {
        reason: BrakeReason,
        circuit_open: bool,
    },
}

impl SubagentGateDecision {
    #[must_use]
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow { .. })
    }

    #[must_use]
    pub fn brake_reason(&self) -> Option<&BrakeReason> {
        match self {
            Self::Allow { .. } => None,
            Self::FallbackSingleAgent { reason, .. } => Some(reason),
        }
    }
}

/// Point-in-time telemetry snapshot of [`SubagentBudgetGuard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentBudgetSnapshot {
    pub policy: SubagentRoutingPolicy,
    pub active_slots: usize,
    pub spent_tokens: u64,
    pub spent_cost_micros: u64,
    pub consecutive_failures: u32,
    pub circuit_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tripped_reason: Option<BrakeReason>,
    pub total_allowed: u64,
    pub total_blocked: u64,
}

/// HarnessTax subagent cost brake preventing default multi-agent inflation.
///
/// Defaults to `SingleAgentFirst`, enforces explicit parallel fan-out (`>= 2`), per-task and
/// cumulative token/cost ceilings, concurrency slot limits, hard `free_pool` pinning, and an
/// automatic circuit breaker on consecutive failures or cumulative overrun.
#[derive(Debug, Clone)]
pub struct SubagentBudgetGuard {
    config: SubagentBudgetConfig,
    active_slots: usize,
    spent_tokens: u64,
    spent_cost_micros: u64,
    consecutive_failures: u32,
    circuit_open: bool,
    tripped_reason: Option<BrakeReason>,
    total_allowed: u64,
    total_blocked: u64,
}

impl Default for SubagentBudgetGuard {
    fn default() -> Self {
        Self::new(SubagentBudgetConfig::default())
    }
}

impl SubagentBudgetGuard {
    /// Creates a new cost brake with the given configuration.
    #[must_use]
    pub fn new(config: SubagentBudgetConfig) -> Self {
        Self {
            config,
            active_slots: 0,
            spent_tokens: 0,
            spent_cost_micros: 0,
            consecutive_failures: 0,
            circuit_open: false,
            tripped_reason: None,
            total_allowed: 0,
            total_blocked: 0,
        }
    }

    /// Returns the active guard configuration.
    #[must_use]
    pub fn config(&self) -> &SubagentBudgetConfig {
        &self.config
    }

    /// Captures the current runtime budget and breaker snapshot.
    #[must_use]
    pub fn snapshot(&self) -> SubagentBudgetSnapshot {
        SubagentBudgetSnapshot {
            policy: self.config.policy,
            active_slots: self.active_slots,
            spent_tokens: self.spent_tokens,
            spent_cost_micros: self.spent_cost_micros,
            consecutive_failures: self.consecutive_failures,
            circuit_open: self.circuit_open,
            tripped_reason: self.tripped_reason.clone(),
            total_allowed: self.total_allowed,
            total_blocked: self.total_blocked,
        }
    }

    /// Evaluates a proposal without mutating counters or reserving slots.
    #[must_use]
    pub fn evaluate(&self, proposal: &SubagentDispatchProposal) -> SubagentGateDecision {
        // 1. Existing open circuit breaker always forces single-agent fallback.
        if self.circuit_open {
            let reason = self
                .tripped_reason
                .clone()
                .unwrap_or(BrakeReason::CostCircuitTripped {
                    spent_tokens: self.spent_tokens,
                    spent_cost_micros: self.spent_cost_micros,
                    max_cumulative_tokens: self.config.max_cumulative_tokens,
                    max_cumulative_cost_micros: self.config.max_cumulative_cost_micros,
                });
            return SubagentGateDecision::FallbackSingleAgent {
                reason,
                circuit_open: true,
            };
        }

        // 2. Paid-tier silent escalation is strictly forbidden.
        let normalized_tier = {
            let trimmed = proposal.requested_cost_tier.trim();
            if trimmed.is_empty() {
                FREE_POOL_COST_TIER
            } else {
                trimmed
            }
        };
        if normalized_tier != FREE_POOL_COST_TIER
            && !(self.config.allow_paid_tier_with_approval && proposal.explicit_paid_approval)
        {
            return SubagentGateDecision::FallbackSingleAgent {
                reason: BrakeReason::PaidTierEscalationForbidden {
                    requested_tier: normalized_tier.to_string(),
                    allowed_tier: self.config.default_cost_tier.clone(),
                },
                circuit_open: false,
            };
        }

        // 3. Routing policy: default SingleAgentFirst requires explicit parallel fan-out >= 2.
        match self.config.policy {
            SubagentRoutingPolicy::SingleAgentOnly => {
                return SubagentGateDecision::FallbackSingleAgent {
                    reason: BrakeReason::SingleAgentOnlyPolicy,
                    circuit_open: false,
                };
            }
            SubagentRoutingPolicy::SingleAgentFirst => {
                let min_required = self.config.min_parallel_tasks.max(2);
                if !proposal.explicit_parallel || proposal.parallel_task_count < min_required {
                    return SubagentGateDecision::FallbackSingleAgent {
                        reason: BrakeReason::SingleAgentFirstRequired {
                            parallel_task_count: proposal.parallel_task_count,
                            min_required,
                            explicit_parallel: proposal.explicit_parallel,
                        },
                        circuit_open: false,
                    };
                }
            }
        }

        // 4. Per-task token and cost ceilings.
        if proposal.estimated_tokens_per_task > self.config.max_tokens_per_task {
            return SubagentGateDecision::FallbackSingleAgent {
                reason: BrakeReason::TaskTokenBudgetExceeded {
                    estimated_tokens: proposal.estimated_tokens_per_task,
                    max_tokens_per_task: self.config.max_tokens_per_task,
                },
                circuit_open: false,
            };
        }
        if proposal.estimated_cost_micros_per_task > self.config.max_cost_micros_per_task {
            return SubagentGateDecision::FallbackSingleAgent {
                reason: BrakeReason::TaskCostBudgetExceeded {
                    estimated_cost_micros: proposal.estimated_cost_micros_per_task,
                    max_cost_micros_per_task: self.config.max_cost_micros_per_task,
                },
                circuit_open: false,
            };
        }

        // 5. Projected cumulative token and cost ceilings (saturating arithmetic).
        let task_count_u64 = u64::try_from(proposal.parallel_task_count).unwrap_or(u64::MAX);
        let projected_tokens = self.spent_tokens.saturating_add(
            proposal
                .estimated_tokens_per_task
                .saturating_mul(task_count_u64),
        );
        if projected_tokens > self.config.max_cumulative_tokens {
            return SubagentGateDecision::FallbackSingleAgent {
                reason: BrakeReason::CumulativeTokenLimitExceeded {
                    spent_tokens: self.spent_tokens,
                    projected_tokens,
                    max_cumulative_tokens: self.config.max_cumulative_tokens,
                },
                circuit_open: false,
            };
        }
        let projected_cost = self.spent_cost_micros.saturating_add(
            proposal
                .estimated_cost_micros_per_task
                .saturating_mul(task_count_u64),
        );
        if projected_cost > self.config.max_cumulative_cost_micros {
            return SubagentGateDecision::FallbackSingleAgent {
                reason: BrakeReason::CumulativeCostLimitExceeded {
                    spent_cost_micros: self.spent_cost_micros,
                    projected_cost_micros: projected_cost,
                    max_cumulative_cost_micros: self.config.max_cumulative_cost_micros,
                },
                circuit_open: false,
            };
        }

        // 6. Slot and concurrency ceilings.
        let requested_slots = if proposal.required_slots == 0 {
            proposal.parallel_task_count
        } else {
            proposal.required_slots
        };
        let next_active = self.active_slots.saturating_add(requested_slots);
        if requested_slots == 0
            || proposal.available_pool_slots < requested_slots
            || next_active > self.config.max_concurrent_slots
        {
            return SubagentGateDecision::FallbackSingleAgent {
                reason: BrakeReason::InsufficientConcurrencySlots {
                    requested_slots,
                    active_slots: self.active_slots,
                    max_concurrent_slots: self.config.max_concurrent_slots,
                    available_pool_slots: proposal.available_pool_slots,
                },
                circuit_open: false,
            };
        }

        // 7. Approved.
        SubagentGateDecision::Allow {
            granted_slots: requested_slots,
            cost_tier: normalized_tier.to_string(),
        }
    }

    /// Evaluates `proposal`, reserving `granted_slots` when allowed and updating telemetry counts.
    pub fn try_acquire(&mut self, proposal: &SubagentDispatchProposal) -> SubagentGateDecision {
        let decision = self.evaluate(proposal);
        match &decision {
            SubagentGateDecision::Allow { granted_slots, .. } => {
                self.active_slots = self.active_slots.saturating_add(*granted_slots);
                self.total_allowed = self.total_allowed.saturating_add(1);
            }
            SubagentGateDecision::FallbackSingleAgent { .. } => {
                self.total_blocked = self.total_blocked.saturating_add(1);
            }
        }
        decision
    }

    /// Records a completed subagent execution, releasing slots and checking cumulative caps.
    pub fn record_success(
        &mut self,
        released_slots: usize,
        actual_tokens: u64,
        actual_cost_micros: u64,
    ) {
        self.active_slots = self.active_slots.saturating_sub(released_slots);
        self.consecutive_failures = 0;
        self.spent_tokens = self.spent_tokens.saturating_add(actual_tokens);
        self.spent_cost_micros = self.spent_cost_micros.saturating_add(actual_cost_micros);
        self.check_cost_circuit();
    }

    /// Records a failed subagent execution, releasing slots and tripping circuit breakers if needed.
    pub fn record_failure(
        &mut self,
        released_slots: usize,
        actual_tokens: u64,
        actual_cost_micros: u64,
        error: Option<String>,
    ) {
        self.active_slots = self.active_slots.saturating_sub(released_slots);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.spent_tokens = self.spent_tokens.saturating_add(actual_tokens);
        self.spent_cost_micros = self.spent_cost_micros.saturating_add(actual_cost_micros);
        if !self.check_cost_circuit()
            && self.config.max_consecutive_failures > 0
            && self.consecutive_failures >= self.config.max_consecutive_failures
        {
            self.circuit_open = true;
            self.tripped_reason = Some(BrakeReason::ConsecutiveFailuresTripped {
                consecutive_failures: self.consecutive_failures,
                threshold: self.config.max_consecutive_failures,
                last_error: error,
            });
        }
    }

    /// Manually resets an open circuit breaker and consecutive-failure counter.
    pub fn reset_circuit(&mut self) {
        self.circuit_open = false;
        self.consecutive_failures = 0;
        self.tripped_reason = None;
    }

    fn check_cost_circuit(&mut self) -> bool {
        if self.spent_tokens > self.config.max_cumulative_tokens
            || self.spent_cost_micros > self.config.max_cumulative_cost_micros
        {
            self.circuit_open = true;
            self.tripped_reason = Some(BrakeReason::CostCircuitTripped {
                spent_tokens: self.spent_tokens,
                spent_cost_micros: self.spent_cost_micros,
                max_cumulative_tokens: self.config.max_cumulative_tokens,
                max_cumulative_cost_micros: self.config.max_cumulative_cost_micros,
            });
            return true;
        }
        false
    }
}
