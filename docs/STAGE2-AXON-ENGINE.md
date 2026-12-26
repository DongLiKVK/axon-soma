# Stage-2 Axon Compute Pool Client & HarnessTax Cost Brake

This document describes the Stage-2 loopback client (`crates/soma-core/src/engine/`) connecting
`soma-core` to the local `axon-rs` compute pool daemon (`http://127.0.0.1:4771`), and the
`SubagentBudgetGuard` cost brake designed to eliminate default multi-agent token inflation.

## 1. Security & Redaction Invariants

- **Strict Loopback Only**: `AxonEngineConfig::validate` permits only `http` with host
  `127.0.0.1`, `localhost`, `::1`, or `[::1]`. Non-loopback hosts (including `0.0.0.0`, `[::]`,
  LAN/public IPs, external domains, and spoofed suffixes such as `127.0.0.1.evil.com`) fail closed
  with `SomaError::NonLoopbackBindForbidden`.
- **No Embedded Credentials / Delimiters**: URLs containing userinfo, query strings, or fragments,
  as well as `timeout_ms == 0`, are rejected with `SomaError::InvalidRequest`.
- **Safe Path Identifiers**: `mission_id` and `job_id` interpolated into URL paths reject `/`, `\`,
  `?`, `#`, `\0`, and `..`.
- **Token Zero-Leak**: `AxonEngineConfig` redacts `mcp_token` as `Some("[REDACTED]")` in `Debug`
  (inherited by `AxonEngineClient`). Invalid auth header errors never echo raw token material.
- **Zero `unsafe`**: Enforced workspace-wide via `#![forbid(unsafe_code)]`.

## 2. Stage-2 `:4771` Protocol Mapping

Existing public signatures (`health`, `status`, `list_jobs`, `swarm_projection`, `dispatch`,
`job_status`, `wait_jobs`, `dispatch_mission`, `mission`, `mission_watch`) remain 100% compatible.

| Client Method | Transport / Endpoint | Purpose |
| --- | --- | --- |
| `submit_mission` | `POST /api/mission` (`action: "run"`) | Submit mission (defaults to `free_pool`), parse `AxonMissionSnapshot` |
| `mission_status` | `GET /api/mission/{mission_id}` | Fetch typed `AxonMissionSnapshot` |
| `steer_mission` | `POST /api/mission` (`action: "steer"`) | Redirect active mission (`amend` or `restart`) |
| `cancel_mission` | `POST /api/mission` (`action: "cancel"`) | Cancel active mission with optional reason |
| `dispatch_with_race_hints` | `POST /mcp` (`axon_dispatch`) | Forward `AxonPoolRaceHints` under hard `free_pool` constraint |
| `dispatch_hedged_race` | `axon_dispatch` + `axon_wait` + `POST /api/jobs/{id}/cancel` | Hedge or race free-pool branches, return winner, cancel slow losers |
| `cancel_job` | `POST /api/jobs/{job_id}/cancel` | Cancel an active job (used for slow-path cancellation) |
| `wait_jobs` / `wait_jobs_typed` | `POST /mcp` (`axon_wait`) | Wait with `mode: "any" \| "all"`, bounded `1..=32` jobs & `<= 600_000` ms |
| `apply_batch` | `POST /mcp` (`axon_apply_batch`) | Validate disjoint `owned_files`, parse applied/bisected slices, degrade to read-only if offline or writer disabled |
| `probe_or_degrade` | `GET /api/status` | Classify `FullWriter`, `ReadonlyOnly`, or `OfflineSingleAgent` |
| `swarm_projection_or_offline` | `GET /api/status` + `GET /api/jobs` | Return offline `SwarmProjection` instead of failing callers |
| `dispatch_guarded` | `SubagentBudgetGuard` + `dispatch` | Enforce cost brake before any network I/O |

### Free-Pool Hard Constraint & Race Hints

`validate_pool_race_hints` enforces:
- `max_cost_tier` must be `"free_pool"` (returns `SomaError::Budget` otherwise).
- `race` must be in `1..=3`.
- `hedge_after_ms` must be `0` (disabled) or in `50..=300_000`.
- `context_symbols` has at most 32 non-blank entries.

In `dispatch_hedged_race`, once a `Completed` winner emerges from `axon_wait(mode: "any")`, every
other dispatched branch is actively cancelled via `POST /api/jobs/{id}/cancel`, recording outcomes in
`cancelled_job_ids` and `failed_cancel_job_ids`.

### Read-Only & Offline Degradation

- `apply_batch` validates `workspace_key`, `1..=32` items, `expected_repo_head` (`>= 7` chars),
  `verify_timeout_ms` (`100..=600_000`), and disjoint normalized `owned_files` *before* sending any
  HTTP request.
- When `:4771` is unreachable/timed out (`SomaError::Io`) or rejects with read-only /
  `writer_disabled` / permission errors, `apply_batch` returns
  `AxonApplyBatchResult::readonly_degraded(...)` (`outcome: ReadonlyDegraded`,
  `degraded_readonly: true`) instead of crashing the caller.

## 3. HarnessTax `SubagentBudgetGuard`

Motivated by UC Berkeley / HF *HarnessTax* findings (default multi-agent spawning inflating cost by
~3.0x without improving task scores), `SubagentBudgetGuard` enforces conservative defaults:

- **Default Policy**: `SubagentRoutingPolicy::SingleAgentFirst` (single tasks stay on the lead
  agent). `SubagentRoutingPolicy::SingleAgentOnly` hard-disables all fan-out.
- **Default Thresholds**:
  - `min_parallel_tasks`: `2` (and requires `explicit_parallel: true`)
  - `max_concurrent_slots`: `4`
  - `max_tokens_per_task`: `32_000`
  - `max_cost_micros_per_task`: `50_000`
  - `max_cumulative_tokens`: `128_000`
  - `max_cumulative_cost_micros`: `250_000`
  - `max_consecutive_failures`: `2`
  - `default_cost_tier`: `"free_pool"`
  - `allow_paid_tier_with_approval`: `false`

### Gate Evaluation Order & `BrakeReason`

1. Open circuit breaker → `ConsecutiveFailuresTripped` or `CostCircuitTripped`.
2. Non-`free_pool` tier without explicit policy + request approval → `PaidTierEscalationForbidden`.
3. Routing policy check → `SingleAgentOnlyPolicy` or `SingleAgentFirstRequired`.
4. Per-task token/cost ceiling → `TaskTokenBudgetExceeded` / `TaskCostBudgetExceeded`.
5. Projected cumulative token/cost ceiling → `CumulativeTokenLimitExceeded` / `CumulativeCostLimitExceeded`.
6. Pool availability and concurrency ceiling → `InsufficientConcurrencySlots`.
7. Approved → `SubagentGateDecision::Allow { granted_slots, cost_tier }`.

### Circuit Breaker Lifecycle

- `record_success` releases slots, resets `consecutive_failures`, accumulates usage, and opens
  `CostCircuitTripped` if cumulative token or cost caps are exceeded.
- `record_failure` releases slots, increments `consecutive_failures`, accumulates usage, and opens
  `CostCircuitTripped` or `ConsecutiveFailuresTripped` when thresholds are reached.
- `reset_circuit` explicitly closes the breaker and resets consecutive failures.

## 4. Offline Verification Gates

Run inside the isolated worktree (`feat/soma-stage2-engine`):

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --test engine_stage2_e2e --locked --offline
cargo test --workspace --locked --offline
```
