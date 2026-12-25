# Codex Architecture Audit (Read-Only Clean-Room Reference)

- **Audited Repository**: `openai/codex`
- **Pinned Commit**: `52baeae2e1fde193e0f879f33ba5c5e39d385686`
- **Release Tags**: `rust-v0.180.0` / `rust-v0.181.0-alpha.7`
- **Commit Timestamp**: `2026-12-23T08:15:05Z`
- **Audit Scope**: Read-only architectural study to derive clean-room Rust design principles for `axon-client-foundation`. No code, prompts, or proprietary wire schemas are copied.

---

## 1. Eight-Area Architecture Audit

### 1.1 `app-server` / Protocol
- **Codex Pattern**: Separates the client-facing JSON-RPC/stdio/websocket transport layer (`app-server`) from core runtime execution via strongly typed request/response/notification envelopes and versioned protocol definitions.
- **Clean-Room Principle**: Define a leaf, dependency-minimal wire contract crate (`axon-protocol`) with explicit semver negotiation, typed streaming events, and strict separation between protocol DTOs and runtime orchestration.

### 1.2 `state` / `rollout` / `thread-store` / Resume
- **Codex Pattern**: Models session execution as append-only event/rollout logs indexed by thread/session identifiers, enabling deterministic replay, warm continuation, and cold/resumed state reconstruction.
- **Clean-Room Principle**: Distinguish `ColdStart`, `WarmSession`, and `ResumedSession` explicitly in protocol and session state. Maintain append-only local session logs with a `ConfirmedWatermark` (last server-acknowledged turn/prefix digest) so resume and cache reuse are provable rather than heuristic.

### 1.3 `context-fragments` / `attachment-store`
- **Codex Pattern**: Breaks prompt assembly into typed fragments with origin metadata and separates bulky binary/text attachments into content-addressed references rather than inlining raw payloads everywhere.
- **Clean-Room Principle**: Represent every prompt input as an `AttributedFragment` carrying a strict `TrustTier` (`Agent < Tool < User`) and `SegmentKind`, with external payloads referenced via SHA-256 `AttachmentRef`. Canonicalize into immutable `CanonicalSegment` entries before hashing or caching.

### 1.4 `history` / `memories/{read,write}`
- **Codex Pattern**: Separates short-term conversation history from persistent cross-session memory read/write pipelines, avoiding conflation between raw transcript replay and distilled memory recall.
- **Clean-Room Principle**: Isolate durable memory indexing/retrieval in `axon-memory` (reconciled with `MemKernel v1.1.0`) while keeping active turn history and live-cut compaction strictly in `axon-session` and `axon-live-cut`. Memory recall enters prompt assembly strictly as `SegmentKind::MemoryRecall` fragments with explicit trust attribution.

### 1.5 `exec` / `sandboxing` / `execpolicy`
- **Codex Pattern**: Routes command and tool execution through a declarative policy evaluator (`execpolicy`) that returns allow/prompt/deny decisions prior to sandboxed execution.
- **Clean-Room Principle**: Model policy evaluation as pure data (`ToolAccessMode`, `ExecDecision::{Allow, PromptUser, Deny}`) in `axon-protocol`, enforced by `axon-ops-adapter` (reconciled with `dsh-ops v0.5.11`). Execution policy is decoupled from provider transport and LLM prompt assembly.

### 1.6 `code-mode` / `code-mode-protocol`
- **Codex Pattern**: Exposes a structured protocol for programmatic multi-tool execution inside a restricted runtime (`code-mode-protocol`) rather than relying on unstructured shell scraping.
- **Clean-Room Principle**: Retain the protocol lesson—typed, schema-validated `ToolSchema`, `ToolCallRequest`, and `ToolCallResult` envelopes—without embedding a JavaScript/V8 engine. All tool invocations remain pure-Rust typed contracts mediated by `axon-ops-adapter`.

### 1.7 `model-provider` / `models-manager`
- **Codex Pattern**: Abstracts HTTP transport, auth headers, SSE decoding, and capability metadata behind provider descriptors and a model registry.
- **Clean-Room Principle**: Keep `axon-gateway` strictly provider-agnostic over pure-Rust HTTP/TLS (`hyper` + `rustls` + `webpki-root-certs`). Capabilities are discovered and recorded via explicit 6-item `ProviderCapabilities` + `ProbeObservation` records rather than hardcoded vendor assumptions.

### 1.8 `diagnostics` / `otel` / `rollout-trace`
- **Codex Pattern**: Captures structured execution traces, latency timings, and token usage alongside rollout artifacts to support post-hoc debugging and performance analysis.
- **Clean-Room Principle**: Separate authoritative `ProviderUsageReceipt` (`UsageProvenance::RealProviderReceipt`) from mock (`SimulatedMockServer`) and fallback estimates (`EstimatedUnavailable`). Emit local, vendor-neutral structured JSONL telemetry in `axon-observability` without forcing OTLP collectors or proprietary telemetry endpoints.

---

## 2. Codex-to-Axon 11-Module Mapping

| Codex Area (`52baeae`) | Axon Target Module(s) | Ownership in `axon-client-foundation` |
|---|---|---|
| `app-server` / protocol | `axon-protocol` | Semver negotiation, wire DTOs, fragments, tool/exec contracts, receipts, capabilities |
| `exec` / `sandboxing` / `execpolicy` / `code-mode-protocol` | `axon-ops-adapter` | Typed tool dispatch, `ExecDecision` enforcement, `dsh-ops` adapter boundary |
| `state` / `rollout` / `thread-store` / resume | `axon-session` | Pure-Rust append-only session store, `SessionMode`, `ConfirmedWatermark`, replay/resume |
| `context-fragments` / `attachment-store` | `axon-context` | Fragment attribution, `TrustTier` ordering, SHA-256 attachment store, canonicalization |
| Prompt prefix stability (implicit in rollout/context) | `axon-cache` | Prefix fingerprinting, cache breakpoint placement, prefix-stability verification |
| Compaction / context window rollover | `axon-live-cut` | Deterministic live-cut compaction (`dsh-live-compact v1.2.2` semantics) preserving watermarks |
| `history` / `memories/{read,write}` | `axon-memory` | Cross-session durable memory recall/write (`MemKernel v1.1.0` clean-room contract) |
| Token/cost accounting (scattered in provider/state) | `axon-budget` | Token/cost budgets, `UsageProvenance` gating, hard/soft limits |
| `model-provider` / `models-manager` | `axon-gateway` | Pure-Rust HTTP/1.1 + rustls transport, SSE decoding, 6-probe capability discovery |
| `diagnostics` / `otel` / `rollout-trace` | `axon-observability` | Vendor-neutral structured traces, rollout audit logs, receipt provenance audit |
| Cross-crate integration harnesses | `tests` | Offline end-to-end tests, local mock HTTP/SSE server, provenance/boundary assertions |

---

## 3. Reusable Clean-Room Principles

1. **Leaf Protocol Crate**: Every cross-module contract is defined once in `axon-protocol` with zero runtime/IO dependencies.
2. **Trust-Attributed Context**: Every fragment carries `TrustTier` (`Agent < Tool < User`) so lower-trust content can never silently override higher-trust instructions.
3. **Watermark-Backed Resumption**: Session resume and prefix cache reuse depend on an explicit `ConfirmedWatermark`, never optimistic assumptions.
4. **Provenance-Honest Accounting**: Token counts use `Option<u64>` and explicit `UsageProvenance`; simulated or estimated numbers are never blended into real provider receipts.
5. **Policy-Before-Execution**: Tool calls require an explicit `ExecDecision` (`Allow`, `PromptUser`, `Deny`) before any side effect occurs.
6. **Pure-Rust, Zero-Unsafe Portability**: No C/C++ FFI, no bundled native databases, no embedded JS/V8 runtime, and `#![forbid(unsafe_code)]` workspace-wide.

---

## 4. Excluded OpenAI-Specific Components

The following `openai/codex` components are **explicitly excluded** from `axon-client-foundation`:

- **ChatGPT OAuth / Account Auth Flows**: Browser PKCE OAuth, ChatGPT session tokens, and OpenAI workspace auth refresh flows.
- **Cloud Rollout & OpenAI Files API**: Remote rollout upload/sync endpoints and OpenAI-hosted file/container attachment storage.
- **Bundled SQLite State (`rusqlite` / `sqlx-sqlite`)**: C-compiled SQLite bindings are excluded in favor of pure-Rust append-only JSONL/file-backed stores.
- **Embedded V8 `code-mode` Runtime**: JavaScript/V8 isolate embedding is excluded; tool execution uses pure-Rust typed schemas and `axon-ops-adapter`.
- **OpenAI Proprietary Headers, Statsig, and OTLP**: `OpenAI-Beta` / internal routing headers, Statsig feature-flag SDKs, and hardcoded OTLP telemetry exporters.
- **Proprietary System Prompts & Personas**: All Codex system prompts, tool descriptions, and model-specific prompt templates are excluded; Axon constructs prompts strictly from caller-supplied fragments.
