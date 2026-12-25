# Axon Client Foundation — Module Boundaries & Ownership Matrix

This document defines the unified 11-module architecture for `axon-client-foundation`. It enforces a **strictly acyclic L0–L5 dependency DAG** and **zero-duplication single ownership** while reconciling four upstream reference lineages:

1. `openai/codex` (`52baeae2e1fde193e0f879f33ba5c5e39d385686`)
2. `dsh-live-compact` (`v1.2.2`)
3. `dsh-ops` (`v0.5.11`, commit `cf918fdebcc257ce77e09c0170d4c78740a92540`)
4. `MemKernel` (`v1.1.0`)

---

## 0. Repository Boundary & Logical Separation from `crates/`

`axon-rs` currently co-locates two **logically separated, zero-coupling** Rust workspaces:

- **Root workspace (`crates/`, 12 crates)**: Headless background compute scheduler and managed development engine daemon (`axon`). Exposes standard **MCP** and **HTTP/SSE** interfaces equally to future first-party standalone clients and all external harnesses (Antigravity, Codex, Claude Code, DSH, etc.).
- **Client foundation workspace (`axon-client-foundation/`, 11/11 implemented modules matching the architecture below)**: Foundation layers for a future standalone first-party client. Maintains its own `Cargo.toml`, `Cargo.lock`, `clippy.toml`, and `target/`. Note: L3 is named **`axon-client-context`** (directory `axon-client-foundation/axon-client-context/`) to prevent crate-name collision with root `crates/axon-context`, and L5 `tests` is packaged as **`axon-client-tests`** (`axon-client-foundation/tests/`).

### Strict Cross-Workspace Isolation Rules
- **Zero code dependency**: No crate in `axon-client-foundation/` may depend on `../crates/*`, and no crate in `crates/` may depend on `axon-client-foundation/`. Enforced by `scripts/check_code_health.py` and `scripts/file_budget.json`.
- **Concept disambiguation** (same/similar names denote distinct responsibilities):
  - **Root `crates/axon-context`** handles headless repo indexing, git-aware sync, CLI output folding, and hash-delta file reading. **Foundation L3 `axon-client-context`** (labeled `axon-context` in early drafts) handles client-side prompt orchestration, fragment attribution, `TrustTier`, attachment refs, and live-cut compaction.
  - **Root `crates/axon-core` & `crates/axon-store`** own the headless engine state machine, budget ledger, and SQLite runtime persistence. **Foundation `axon-budget`, `axon-session`, and `axon-cache`** own client-side provenance budget gating, rollout watermark ledgers, and prompt-prefix cache stability.
- **Physical split triggers** (extract `axon-client-foundation/` into its own repository, e.g., `axon-client`, when **any** trigger is reached):
  1. Beginning standalone client shell / UI implementation with an independent release cadence.
  2. Adopting a different open-source or proprietary license than core `AGPL-3.0-only`.
  3. Preparing `axon-rs` for public repository launch or external contributor PRs.

---

## 1. Strictly Acyclic L0–L5 11-Module Dependency DAG

```mermaid
flowchart TD
    tests["L5: tests (integration harness)"]
    gw["L4: axon-gateway"]
    context["L3: axon-context"]
    livecut["L2: axon-live-cut"]
    ops["L1: axon-ops-adapter"]
    session["L1: axon-session"]
    cache["L1: axon-cache"]
    memory["L1: axon-memory"]
    budget["L1: axon-budget"]
    obs["L1: axon-observability"]
    proto["L0: axon-protocol (leaf)"]

    ops --> proto
    session --> proto
    cache --> proto
    memory --> proto
    budget --> proto
    obs --> proto

    livecut --> proto
    livecut --> session
    livecut --> cache

    context --> proto
    context --> ops
    context --> session
    context --> cache
    context --> livecut
    context --> memory
    context --> budget

    gw --> proto
    gw --> context
    gw --> cache
    gw --> budget
    gw --> obs

    tests --> proto
    tests --> ops
    tests --> session
    tests --> cache
    tests --> memory
    tests --> budget
    tests --> obs
    tests --> livecut
    tests --> context
    tests --> gw
```

### Strict DAG Invariants (L0–L5)
- **L0 (`axon-protocol`)** is the universal leaf crate: it depends on **zero** sibling crates and **zero** network/filesystem runtimes.
- **L1 (`axon-ops-adapter`, `axon-session`, `axon-cache`, `axon-memory`, `axon-budget`, `axon-observability`)** depend **only** on L0 (`axon-protocol`).
- **L2 (`axon-live-cut`)** depends only on L0 (`axon-protocol`) and L1 (`axon-session`, `axon-cache`).
- **L3 (`axon-context`)** sits strictly above `axon-ops-adapter`, `axon-cache`, `axon-live-cut`, `axon-memory`, `axon-budget`, and `axon-session` (plus L0 `axon-protocol`), assembling attributed, policy-checked, cache-aligned prompt context without any downward or lateral cycles.
- **L4 (`axon-gateway`)** depends only on `axon-protocol`, `axon-context`, `axon-cache`, `axon-budget`, and `axon-observability`.
- **L5 (`tests`)** is the top-level integration verification crate; no production crate may depend on `tests`.
- **No upward or lateral edges**: every dependency strictly satisfies `layer(from) > layer(to)`.
- **Workspace Isolation**: No crate in `axon-client-foundation/` may depend on `../crates/*` or inherit the outer repository's `Cargo.toml`.

---

## 2. Module Responsibilities

| # | Module | Layer | Direct Sibling Deps | Single Responsibility |
|---|---|---|---|---|
| 1 | `axon-protocol` | L0 (Leaf) | None | Wire types, semver negotiation, `TrustTier`, `AttributedFragment`, `AttachmentRef`, `CanonicalSegment`, tool/exec contracts, `PromptPlan`, `UsageProvenance`, `ProviderUsageReceipt`, `ProviderCapabilities` (6 probes), versioned `GatewayRequest`/`GatewayResponse`/`GatewayStreamEvent`, `ProtocolError`. |
| 2 | `axon-ops-adapter` | L1 | `axon-protocol` | Pure-Rust, pluggable adapter pinned to `dsh-ops v0.5.11` (`cf918fd`): defines 6 core traits (`ToolDirectory`, `SchemaLoader`, `BatchExecutor`/PTC, `ResultStore`, `CapabilityProbe`, `ExecutorPolicy`), JSON-RPC 2.0 / optional external stdio process boundary, `OpsProviderRegistry` hot-swap, and hard rejection of legacy `FastCtx`, `background`, and `ops_job_*`. |
| 3 | `axon-session` | L1 | `axon-protocol` | Pure-Rust append-only session/rollout ledger, `SessionMode` transitions (`ColdStart`/`WarmSession`/`ResumedSession`), and `ConfirmedWatermark` persistence and replay. |
| 4 | `axon-cache` | L1 | `axon-protocol` | Deterministic prefix canonicalization, SHA-256 prefix fingerprinting, cache-breakpoint planning, and prefix-stability diff diagnostics. |
| 5 | `axon-memory` | L1 | `axon-protocol` | Clean-room `MemKernel v1.1.0` contract: durable cross-session memory read/write, provenance tagging, and recall output strictly as `SegmentKind::MemoryRecall` fragments. |
| 6 | `axon-budget` | L1 | `axon-protocol` | Token/cost budget enforcement, receipt ledger keyed by `UsageProvenance`, and strict gating so `SimulatedMockServer` or `EstimatedUnavailable` never count as real billing receipts. |
| 7 | `axon-observability` | L1 | `axon-protocol` | Vendor-neutral structured JSONL event/trace sink, latency metrics, capability probe logs, and rollout audit export (no OTLP/Statsig lock-in). |
| 8 | `axon-live-cut` | L2 | `axon-protocol`, `axon-session`, `axon-cache` | Clean-room `dsh-live-compact v1.2.2` engine: live-cut compaction triggers, watermark-preserving history folding, and prefix-cache-friendly `PromptPlan` regeneration. |
| 9 | `axon-context` | L3 | `axon-protocol`, `axon-ops-adapter`, `axon-session`, `axon-cache`, `axon-live-cut`, `axon-memory`, `axon-budget` | Unified context orchestration: fragment ingestion, `TrustTier` normalization (`Agent < Tool < User`), SHA-256 `AttachmentRef` storage, progressive tool-schema/result-preview integration, compaction/memory/budget coordination, and deterministic `CanonicalSegment` rendering. |
| 10 | `axon-gateway` | L4 | `axon-protocol`, `axon-context`, `axon-cache`, `axon-budget`, `axon-observability` | Pure-Rust HTTP/1.1 + `rustls` (`ring`, `webpki-root-certs`) provider transport, SSE stream decoding, 6-probe capability discovery, and `ProviderUsageReceipt` extraction. |
| 11 | `tests` | L5 | All 10 crates | Offline end-to-end integration tests, loopback mock HTTP/SSE provider server (`UsageProvenance::SimulatedMockServer`), DAG/boundary regression checks. |

---

## 3. Zero-Duplication Ownership Matrix

| Concern | Authoritative Owner | Reconciled Upstream Lineage | Explicitly Prohibited Elsewhere |
|---|---|---|---|
| Wire DTOs & semver negotiation | `axon-protocol` | `openai/codex` (`52baeae` `app-server`) | No duplicate request/response/receipt/capability structs in `axon-gateway`, `axon-session`, or `axon-ops-adapter`. |
| Tool directory, on-demand schema loader, PTC batch execution, result store, capability probe, & exec policy (`Allow`/`PromptUser`/`Deny`) | `axon-ops-adapter` (wire types in `axon-protocol`) | `dsh-ops` (`v0.5.11` / `cf918fd`) + `codex` `execpolicy` | No shell/exec policy heuristics in `axon-gateway`, `axon-context`, or `axon-session`. No `FastCtx`, `background`, or `ops_job_*`. |
| Session log & `ConfirmedWatermark` | `axon-session` | `openai/codex` (`52baeae` `rollout`/`thread-store`) | No parallel SQLite thread store; no watermark mutation inside `axon-gateway` or `axon-memory`. |
| Prefix fingerprinting & cache breakpoints | `axon-cache` | `dsh-live-compact` (`v1.2.2`) + `codex` prompt stability | No ad-hoc prompt hashing in `axon-gateway`, `axon-context`, or `axon-live-cut`. |
| Cross-session durable memory (read/write/recall) | `axon-memory` | `MemKernel` (`v1.1.0`) + `codex` `memories/{read,write}` | No cross-session memory storage inside `axon-session`, `axon-context`, or `axon-live-cut`. |
| Token accounting & provenance-gated budgets | `axon-budget` | Clean-room Axon requirement | No silent mixing of `RealProviderReceipt` and `SimulatedMockServer` in `axon-gateway` or `axon-observability`. |
| Structured traces & diagnostic audit logs | `axon-observability` | `openai/codex` (`52baeae` `diagnostics`/`rollout-trace`) | No OTLP/Statsig dependencies; no direct stdout logging in library crates. |
| Live-cut compaction & summary folding | `axon-live-cut` | `dsh-live-compact` (`v1.2.2`) | No compaction logic inside `axon-session`, `axon-context`, or `axon-memory`. |
| Context orchestration, fragment attribution, `TrustTier`, & SHA-256 attachments | `axon-context` | `openai/codex` (`52baeae` `context-fragments`/`attachment-store`) | No raw attachment blobs in `axon-session` logs or `axon-memory` indices; no untrusted fragment promotion. |
| HTTP/TLS transport, SSE, & 6-item capability probes | `axon-gateway` | `openai/codex` (`52baeae` `model-provider`) | No HTTP clients, TLS configs, or vendor headers outside `axon-gateway`. |
| End-to-end & mock-server verification | `tests` | Clean-room Axon verification | No mock server or test-only provenance overrides compiled into production crates. |

---

## 4. `axon-ops-adapter` Interface Contract & Replaceability

`axon-ops-adapter` is the sole L1 boundary for tool/ops backends, pinned to **`dsh-ops v0.5.11` (`cf918fd` / `cf918fdebcc257ce77e09c0170d4c78740a92540`)** on wire protocol **`1.0.0`**.

### Six Core Interfaces
1. **`ToolDirectory`** (`list_directory`, `search_tools`): Compact progressive discovery returning `ToolDirectoryEntry` summaries and tags without eagerly loading full JSON schemas.
2. **`SchemaLoader`** (`load_schemas`): On-demand loading of canonical `ToolSchema` definitions bundled with SHA-256 digests (`LoadedToolSchema`), rejecting legacy APIs.
3. **`BatchExecutor` / PTC** (`execute_batch`): Programmatic tool-calling batch executor with topological dependency ordering (`depends_on`), concurrency capping (`max_concurrency`), pre-call policy enforcement, and automatic output offloading when exceeding `inline_byte_budget`.
4. **`ResultStore`** (`put`, `read_range`, `preview`): Content-addressed out-of-band storage (`ResultHandle`) supporting UTF-8 char-boundary-safe byte-budget previews and paginated range reads (`offset`/`limit`).
5. **`CapabilityProbe`** (`probe_capabilities`, `verify_pinned_compatibility`): Reports `OpsCapabilities` (transport, protocol semver, batch/offload support, concurrency) and verifies semver compatibility plus exact pinned `dsh-ops` version/commit alignment.
6. **`ExecutorPolicy`** (`evaluate`): Deterministic pre-execution gate returning `ExecDecision::Allow`, `ExecDecision::PromptUser`, or `ExecDecision::Deny` (with `RuleBasedExecutorPolicy` as the default implementation and hard rejection of `FastCtx`, `background`, and `ops_job_*`).

### Optional External Process Boundary & Future Replaceability
- **Optional External Process Boundary**: Out-of-process backends (such as an external `dsh-ops` binary) communicate strictly across an optional stdio JSON-RPC 2.0 boundary (`OpsTransportKind::ExternalProcessStdio`, `OpsProcessSpec`, `OpsJsonRpcRequest`/`OpsJsonRpcResponse`). `axon-ops-adapter` never links `dsh-ops` as a Rust crate dependency, and `DisabledOpsProvider` provides a clean fail-closed fallback when external ops execution is disabled.
- **Future Replaceability**: All 6 traits compose into the `OpsProvider` supertrait managed by `OpsProviderRegistry` (`register`, `hot_swap`, `active`). Any future ops backend—in-process mock (`MockOpsProvider`), pinned `dsh-ops v0.5.11` subprocess, or a clean-room replacement—can be swapped at runtime without modifying `axon-context` (L3) or upper layers.
