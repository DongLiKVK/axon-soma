# Axon Soma

Pure-Rust, same-core dual-surface client for **AXON** — combining a native terminal UI (`ratatui`) and a high-craft Tauri desktop workbench (with in-window **Studio ↔ Geek TUI** view switching) over one shared local session bridge (`soma-core`).

> Always use the full product name **Axon Soma** (repository `axon-soma`) to avoid collision with unrelated `soma` projects.

## License

Licensed under **AGPL-3.0-only** — see [LICENSE](LICENSE).

## Workspace Architecture

| Layer | Crate | Responsibility |
| --- | --- | --- |
| L0 | `crates/axon-protocol` | Versioned wire DTOs, semver negotiation, `TrustTier`, `PromptPlan`, `UsageProvenance`, 6-probe capabilities |
| L1 | `crates/axon-ops-adapter` | Pluggable tool directory, on-demand schema loader, PTC batch executor, result store, policy gate |
| L1 | `crates/axon-cache` | Canonical prefix fingerprinting, cache breakpoints, stability diff diagnostics |
| L1 | `crates/axon-session` | Append-only JSONL session rollout ledger and `ConfirmedWatermark` replay |
| L1 | `crates/axon-budget` | Provenance-gated dual-track token/cost budgets |
| L1 | `crates/axon-memory` | Durable cross-session JSONL memory store (`SegmentKind::MemoryRecall`, no trust promotion) |
| L1 | `crates/axon-observability` | Vendor-neutral JSONL trace sink & deterministic rollout audit export |
| L2 | `crates/axon-live-cut` | Watermark-preserving live-cut compaction engine |
| L3 | `crates/axon-client-context` | Unified context orchestration, SHA-256 attachments, progressive tools, real-budget gating |
| L4 | `crates/axon-gateway` | Pure-Rust HTTP/1.1 + `rustls` (`ring` + `webpki-root-certs`) transport, SSE decoder, capability probe |
| L4.5 | `crates/soma-core` | Loopback-only local session bridge daemon (`127.0.0.1:4780`) & hot-handoff API for TUI + Desktop |
| L5 | `apps/soma-tui` | Native pure-Rust `ratatui` + `crossterm` terminal UI with live SSE hot-handoff |
| L5 | `apps/soma-desktop` | Dual-mode desktop workbench (**Studio ↔ Geek TUI** via `Ctrl+Shift+T`) with embedded/attached loopback proxy, `axon-rs 4771` telemetry, and native `soma-tui` handoff |
| L5 | `tests` (`axon-client-tests`) | Offline loopback mock provider harness & full-stack end-to-end integration tests |

All crates enforce `#![forbid(unsafe_code)]`, `missing_debug_implementations = "warn"`, and `clippy::all = "warn"`.

## Build & Verify

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --locked --offline
cargo run --locked -p soma-core -- version
cargo run --locked -p soma-core -- engine-status
cargo run --locked -p soma-tui -- --embedded --check
cargo run --locked -p soma-tui -- --embedded
cargo run --locked -p soma-desktop -- --check
cargo run --locked -p soma-desktop -- --no-launch
cargo run --locked -p soma-desktop
cargo run --locked -p soma-desktop -- --bridge-url http://127.0.0.1:4780
```

## Desktop Shell Note (`x86_64-pc-windows-gnu`)

On `x86_64-pc-windows-gnu` (MinGW-w64 without MSVC `cl.exe`), `soma-desktop` uses a zero-extra-crate pure-Rust loopback HTTP/1.1 + SSE server and launches a borderless Edge/Chromium `--app=` desktop window (`apps/soma-desktop/src/launcher.rs`). The zero-bundler frontend in `apps/soma-desktop/ui/` is Tauri-v2-ready, accompanied by `apps/soma-desktop/tauri.conf.reference.json` for drop-in native Tauri v2 builds on MSVC/macOS/Linux.

## Roadmap

1. **Foundation (Done)**: 11/11 pure-Rust crates migrated from `axon-rs/axon-client-foundation` with 83 offline tests.
2. **Session Bridge + Engine Link (Done)**: Loopback-only `soma-core` daemon connected directly to `axon-rs` (`127.0.0.1:4771`) with 14 tests.
3. **Dual Surfaces (Done)**:
   - **3A (`apps/soma-tui`, Done)**: Native `ratatui` + `crossterm` TUI with live SSE hot-handoff, streaming `TurnDelta` coalescing, `4771 Jobs` sidebar, O(1) 200-entry ring buffer, slash commands (`/new`, `/switch`, `/mode`, `/live`, `/gateway`, `/jobs`, `/dispatch`, `/engine`, `/mem`, `/recall`, `/audit`, `/help`, `/quit`), and `--check` headless rendering smoke (8 tests).
   - **3B (`apps/soma-desktop`, Done)**: Dual-mode **Studio ↔ Geek TUI** desktop workbench (`Ctrl+Shift+T`), live `axon-rs 4771` pool & jobs telemetry, Memory write/recall, Rollout Audit export, embedded & `--bridge-url` attached streaming SSE proxy, and one-click `Open Native TUI` hot-handoff (6 tests).
4. **Kernel + Thin-View Polish (Done)**:
   - L4 `axon-gateway`: OpenAI-compatible `POST .../chat/completions` streaming SSE (`send_openai_chat_stream`) + callback-based `axon-protocol` streaming (`send_stream_with_callback`), preserving trust tiers and honest cached-token usage provenance (10 tests).
   - L4.5 `soma-core`: In-memory runtime gateway config (`GET/POST /v1/gateway`, secrets never persisted to disk), `BridgeEvent::TurnDelta` live streaming, assistant reply ledger persistence, and bounded chronological paging (`GET /v1/sessions/{id}/records?before_seq=&limit=`) (17 tests).
   - Thin-View Studio UI: Pure-DOM Markdown/code/diff renderer with `Copy` button (zero `innerHTML`), `MAX_DOM_CARDS = 80` O(1) window with `Load Older History`, in-memory **Gateway** drawer (`OpenAI Compat` / `Ollama Local` / `Axon Protocol` presets), and verified zero-overflow responsive layout down to `848×800`.
