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
| L5 | `tests` (`axon-client-tests`) | Offline loopback mock provider harness & full-stack end-to-end integration tests |

All crates enforce `#![forbid(unsafe_code)]`, `missing_debug_implementations = "warn"`, and `clippy::all = "warn"`.

## Build & Verify

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo run --locked -p soma-core -- version
cargo run --locked -p soma-core -- engine-status
cargo run --locked -p soma-tui -- --embedded --check
cargo run --locked -p soma-tui -- --embedded
```

## Roadmap

1. **Foundation (Done)**: 11/11 pure-Rust crates migrated from `axon-rs/axon-client-foundation` with 83 offline tests.
2. **Session Bridge + Engine Link (Done)**: Loopback-only `soma-core` daemon connected directly to `axon-rs` (`127.0.0.1:4771`) with 14 tests.
3. **Dual Surfaces (In Progress)**:
   - **3A (`apps/soma-tui`, Done)**: Native `ratatui` + `crossterm` TUI with live SSE hot-handoff, slash commands (`/new`, `/mode`, `/dispatch`, `/engine`, `/mem`, `/recall`, `/audit`, `/help`, `/quit`), and `--check` headless rendering smoke.
   - **3B (`apps/soma-desktop`, Next)**: Tauri desktop workbench with in-window **Studio ↔ Geek TUI** toggle.
