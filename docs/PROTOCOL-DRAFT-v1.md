# Axon Client Protocol & Ops Adapter Protocol — Draft v1.0.0

- **Protocol Version**: `1.0.0` (`PROTOCOL_VERSION = "1.0.0"`)
- **Status**: Draft v1.0.0 (Wave 1 Foundation)
- **Authoritative Implementation**: `axon-client-foundation/axon-protocol`

---

## 1. Design Mandates & Explicit Prohibitions

### 1.1 Pure-Rust, Provider-Agnostic Defaults
- All protocol types serialize deterministically to UTF-8 JSON (`serde` / `serde_json`).
- No `unsafe` code, no native C/C++ bindings, no CUDA/GPU runtime assumptions, no Niubash shell dependencies, and **no local-model defaults** (callers must explicitly configure a provider endpoint and model identifier).

### 1.2 Prohibited Legacy Identifiers
To prevent architectural drift from deprecated prototypes, the protocol and `axon-ops-adapter` **strictly forbid** the following legacy identifiers in tool schemas, tool call requests, and capability names:
- `FastCtx` (and any case-insensitive variant such as `fastctx` / `fast_ctx`)
- `background` (legacy untyped background job tool)
- `ops_job_*` (any identifier with prefix `ops_job_`, e.g., `ops_job_start`, `ops_job_status`, `ops_job_cancel`)

Any request or schema registration referencing a forbidden legacy identifier MUST fail with `ProtocolError::ForbiddenLegacyIdentifier`.

---

## 2. Version Negotiation

Every wire envelope (`GatewayRequest`, `GatewayResponse`, `GatewayStreamEvent`) and `PromptPlan` carries a `ProtocolVersion { major, minor, patch }` encoded as a semver string `"MAJOR.MINOR.PATCH"`.

### Negotiation Rules (`ProtocolVersion::negotiate(client, server)`)
1. **Major Version**: MUST match exactly (`client.major == server.major`). Mismatches fail with `ProtocolError::IncompatibleMajorVersion`.
2. **Minor Version**: Negotiated version selects `min(client.minor, server.minor)` so both peers operate on their highest common feature set.
3. **Patch Version**: When `client.minor == server.minor`, negotiated patch selects `min(client.patch, server.patch)`; otherwise the patch of the lower-minor peer is used.

---

## 3. Capability Negotiation (6-Item Probe Matrix)

Provider prompt-cache capabilities MUST NOT be guessed from model names alone. `axon-gateway` records explicit probe results in `ProviderCapabilities`, containing 6 named prompt-cache fields plus `probe_evidence: Vec<ProbeObservation>`:

| # | Capability Field | Type | Meaning |
|---|---|---|---|
| 1 | `supports_prefix_cache` | `Option<bool>` | Whether the provider supports stable prefix prompt caching |
| 2 | `cache_ttl_secs` | `Option<u64>` | Observed prompt-cache time-to-live in seconds |
| 3 | `min_cacheable_prefix_tokens` | `Option<u64>` | Observed minimum prefix token threshold required for caching |
| 4 | `requires_request_affinity` | `Option<bool>` | Whether cache hits require session/routing affinity across turns |
| 5 | `supports_cached_usage_receipt` | `Option<bool>` | Whether the provider emits authoritative cached-token counts in usage receipts |
| 6 | `invalidates_on_model_switch` | `Option<bool>` | Whether switching models invalidates an existing cached prefix |

All 6 fields use `Option<_>` so `None` (unprobed/unknown) is strictly distinguished from `Some(false)` (verified unsupported).

Each `ProbeObservation` in `probe_evidence` records:
- `probe_name`: canonical prompt-cache probe identifier
- `observed: Option<serde_json::Value>` (`None` = unprobed/unknown, `Some(true)` / numeric value = verified observation, `Some(false)` = verified unsupported)
- `observed_latency_ms: Option<u64>`
- `detail: Option<String>`
- `provenance: UsageProvenance` (distinguishing live provider probes from local mock probes)

---

## 4. Context Fragments, Trust Tiers, & Attachments

### 4.1 `TrustTier` Ordering
Every fragment and attachment carries an explicit trust tier with a strict total order:
```
TrustTier::Agent < TrustTier::Tool < TrustTier::User
```
- `Agent`: model-generated summaries, self-notes, or speculative recalls (lowest trust).
- `Tool`: outputs produced by external tools, files, or adapters.
- `User`: direct user instructions and explicit operator directives (highest trust).

Downstream context assembly (`axon-context`) MUST preserve trust attribution and MUST NOT silently promote `Agent` or `Tool` content to `User`.

### 4.2 `AttributedFragment`, `AttachmentRef`, & `CanonicalSegment`
- `AttributedFragment`: raw input unit with `id`, `kind: SegmentKind`, `trust_tier`, `source`, `content`, and optional `token_estimate: Option<u64>`.
- `AttachmentRef`: out-of-band payload reference with `id`, `media_type`, `sha256` (64 lowercase hex chars), `byte_len`, `uri`, `trust_tier`, and optional `label`.
- `CanonicalSegment`: normalized, cache-addressable unit containing `segment_id`, `kind`, `trust_tier`, `cacheable`, `content`, `content_sha256`, and `attachments: Vec<AttachmentRef>`.

---

## 5. Session Modes & Confirmed Watermark

### 5.1 `SessionMode`
- `ColdStart`: fresh session with no prior confirmed turns.
- `WarmSession`: active in-memory session continuing immediately from the last confirmed turn.
- `ResumedSession`: session reconstructed from persistent append-only logs (`axon-session`).

### 5.2 `ConfirmedWatermark`
`ConfirmedWatermark` records the last provider-acknowledged state boundary:
- `turn_index: u64`: monotonic confirmed turn number.
- `prefix_sha256: String`: SHA-256 digest of the canonical prefix confirmed at that turn.
- `confirmed_segment_count: usize`: number of canonical prefix segments covered by the watermark.

`axon-live-cut` and `axon-cache` rely on `ConfirmedWatermark` to ensure live compaction never invalidates unconfirmed state or fabricates cache continuity.

---

## 6. Ops Adapter Protocol (`ToolSchema`, `ToolCallRequest/Result`, `ExecDecision`)

### 6.1 `ToolAccessMode`
Declares the side-effect class of a tool:
- `ReadOnly`: pure inspection, no workspace/network mutation.
- `WorkspaceWrite`: mutates files within the isolated workspace boundary.
- `NetworkAccess`: performs outbound network I/O.
- `Privileged`: elevated host/system action requiring explicit operator approval.

### 6.2 `ToolSchema`, `ToolCallRequest`, & `ToolCallResult`
- `ToolSchema`: `name`, `description`, `access_mode`, `input_schema: serde_json::Value`, `idempotent: bool`. Validated against forbidden legacy identifiers (`FastCtx`, `background`, `ops_job_*`).
- `ToolCallRequest`: `call_id`, `tool_name`, `arguments: serde_json::Value`, `access_mode`, `timeout_ms: Option<u64>`.
- `ToolCallResult`: `call_id`, `tool_name`, `ok: bool`, `output: serde_json::Value`, `error: Option<String>`, `duration_ms: Option<u64>`.

### 6.3 `ExecutorPolicy` & `ExecDecision`
Before executing any `ToolCallRequest`, `axon-ops-adapter` evaluates the active `ExecutorPolicy` and returns an `ExecDecision`:
- `Allow { reason }`: permitted to execute immediately.
- `PromptUser { reason, summary }`: execution MUST pause for explicit user confirmation.
- `Deny { reason }`: execution is blocked and returned as a policy denial error.

---

## 7. PromptPlan & Usage Provenance

### 7.1 `PromptPlan`
Produced by `axon-context` / `axon-cache` / `axon-live-cut` and consumed by `axon-gateway`:
- `protocol_version: ProtocolVersion`
- `session_mode: SessionMode`
- `confirmed_watermark: Option<ConfirmedWatermark>`
- `prefix_segments: Vec<CanonicalSegment>` (stable, cache-eligible prefix)
- `dynamic_segments: Vec<CanonicalSegment>` (per-turn volatile tail)
- `tools: Vec<ToolSchema>`
- `estimated_input_tokens: Option<u64>`
- `prefix_fingerprint: String` (SHA-256 over canonical `prefix_segments`)

### 7.2 `UsageProvenance` & `ProviderUsageReceipt`
To prevent mock or estimated numbers from being confused with real provider billing receipts:
- `UsageProvenance::RealProviderReceipt`: parsed directly from a real upstream LLM provider response.
- `UsageProvenance::SimulatedMockServer`: emitted by a local test/mock HTTP server.
- `UsageProvenance::EstimatedUnavailable`: provider omitted usage fields; values are absent or local estimates only.

`ProviderUsageReceipt` stores all numeric counters as `Option<u64>` (`input_tokens`, `output_tokens`, `cached_input_tokens`, `cache_write_tokens`, `reasoning_tokens`, `total_tokens`) plus `provenance` and `request_id: Option<String>`. Missing fields MUST remain `None` rather than silently defaulting to `0`.

---

## 8. Versioned Gateway Wire Envelopes

- **`GatewayRequest`**: carries `protocol_version`, `request_id`, `model`, `plan: PromptPlan`, `stream: bool`, `max_output_tokens: Option<u64>`, `temperature: Option<f32>`.
- **`GatewayResponse`**: carries `protocol_version`, `request_id`, `model`, `output_text: String`, `tool_calls: Vec<ToolCallRequest>`, `usage: ProviderUsageReceipt`, `finish_reason: Option<String>`.
- **`GatewayStreamEvent`**: versioned envelope (`protocol_version`, `request_id`, `sequence: u64`, `payload: GatewayStreamPayload`) covering:
  - `TextDelta { delta }`
  - `ToolCallDelta { call_id, tool_name, arguments_delta }`
  - `ToolCallReady { request }`
  - `Usage { receipt }`
  - `Completed { finish_reason }`
  - `Error { code, message }`
