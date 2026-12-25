# Axon Soma Local Session Bridge Protocol (`soma-core` v0.1.0)

`soma-core` binds strictly to loopback (`127.0.0.1`, `::1`, or `localhost`, default `127.0.0.1:4780`) and refuses non-loopback addresses (`NonLoopbackBindForbidden`). It is the single local owner of session ledgers, memory, attachments, traces, prompt plans, and confirmed cache watermarks so **native TUI** (`native_tui`) and **Tauri Desktop** (`studio` / `geek_tui`) can attach, detach, and hot-handoff seamlessly.

## HTTP/1.1 Endpoints

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/health` | Service version, protocol version, license, and active session count |
| `GET` | `/v1/sessions` | List in-memory and disk-persisted sessions (`SessionSummary[]`) |
| `POST` | `/v1/sessions` | Create a new session (`CreateSessionRequest` → `SessionSummary`) |
| `GET` | `/v1/sessions/{id}` | Resume/inspect a session (`SessionDetail` incl. rollout records & provenance counts) |
| `POST` | `/v1/sessions/{id}/attach` | Attach a TUI or Desktop surface (`AttachClientRequest` → `SessionDetail`) |
| `POST` | `/v1/sessions/{id}/view-mode` | Switch active `ViewMode` (`studio` / `geek_tui` / `native_tui`) and broadcast live event |
| `POST` | `/v1/sessions/{id}/turns` | Run context assembly (+ optional live gateway call) and advance watermark (`SubmitTurnRequest` → `TurnOutcome`) |
| `GET` | `/v1/sessions/{id}/events` | Live SSE stream (`text/event-stream`) emitting `BridgeEvent` JSON frames for `{id}` |
| `GET` | `/v1/sessions/{id}/audit` | Deterministic `RolloutAuditExport` with strict `UsageProvenance` separation |
| `POST` | `/v1/memory` | Persist a durable `MemoryEntry` (content-addressed JSONL) |
| `POST` | `/v1/memory/recall` | Lexical recall returning `MemoryRecallHit[]` strictly as `SegmentKind::MemoryRecall` |
| `GET` | `/v1/engine/health` | Proxy health from local `axon-rs` compute engine (`127.0.0.1:4771`) |
| `GET` | `/v1/engine/status` | Proxy live slot counts, active jobs, and pool status from `axon-rs` |
| `GET` | `/v1/engine/jobs` | Proxy job list from `axon-rs` (`GET /api/jobs`) |
| `GET` | `/v1/engine/jobs/{job_id}` | Query a job receipt from `axon-rs` via MCP `axon_job_status` |
| `POST` | `/v1/sessions/{id}/dispatch` | Dispatch work to `axon-rs` via MCP `axon_dispatch` (defaults to `free_pool`), trace + broadcast `engine_dispatched` |

## Invariants

- **Safe Session IDs**: Only ASCII alphanumeric, `-`, and `_` (prevents path traversal).
- **Loopback Only**: Non-loopback bind hosts fail closed with `NonLoopbackBindForbidden`.
- **Provenance Honesty**: Simulated/mock gateway receipts never increment `real_billed_receipts`.
- **No Secret Leakage**: `ProviderAuth::Bearer` redacts its inner value in `Debug` output.
- **No Implicit Local Model Default**: Live turns require explicit `GatewayConfig`; offline planning uses `dry_run: true`.
