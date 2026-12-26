# Axon Soma

Pure-Rust, same-core dual-surface client for **AXON** — combining a unified `soma` CLI, a native terminal UI (`ratatui`), and a high-craft Tauri desktop workbench (with in-window **Studio ↔ Geek TUI** view switching) over one shared local session bridge (`soma-core`).

Website: https://axonsoma.com · Issues: https://github.com/DongLiKVK/axon-soma/issues

> Always use the full product name **Axon Soma** (repository `axon-soma`) to avoid collision with unrelated `soma` projects.

## One-Line Install

**Windows (PowerShell, no admin required):**

```powershell
irm https://github.com/DongLiKVK/axon-soma/releases/latest/download/install.ps1 | iex
```

**macOS / Linux:**

```bash
curl -fsSL https://github.com/DongLiKVK/axon-soma/releases/latest/download/install.sh | bash
```

Both installers verify `SHA256SUMS.txt` before extracting and support `SOMA_VERSION` and `SOMA_MIRROR_URL`. See [docs/RELEASE-INSTALL.md](docs/RELEASE-INSTALL.md) for details and desktop `.exe`/`.msi` installers.

## Unified `soma` CLI

```bash
soma                          # Launch native embedded TUI (-c, -r [id], --workspace)
soma -p "summarize src/"      # Headless CI/pipe execution (all soma-core run flags supported)
git diff | soma -p "review"   # Pipe stdin into headless review
soma doctor [--json]          # Offline-safe sandbox, gateway, tiers, LSP, :4771, skills/MCP report
soma migrate --from-claude    # Read-only preview of Claude Code migration (add --apply to write)
soma daemon                   # Start loopback :4780 local session bridge (alias: serve)
soma desktop                  # Launch sibling soma-desktop workbench if installed
soma version [--json]         # Version, protocol version, and LicenseRef-MITNC-1.1
```

Progressive tool schema loading (`tool_loading_mode = "progressive"`, default) sends only the 8 core workspace tools + `load_tools` on Round 1 and activates LSP/git/plan/subagent/background/MCP tools on demand, cutting first-round tool schema bytes significantly while preserving KV-Cache prefix stability. Override via `.soma/config.json` or `SOMA_TOOL_LOADING_MODE=full`.

## License

[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-red.svg)](LICENSE)

Licensed under **MIT + No Capture License (MITNC-1.1)** (`LicenseRef-MITNC-1.1`, source-available) — see [LICENSE](LICENSE).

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
cargo run --locked --offline --bin soma -- version
cargo run --locked --offline --bin soma -- doctor
cargo run --locked --offline -p soma-core -- version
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
   - L4 `axon-gateway`: OpenAI-compatible `POST .../chat/completions` streaming SSE (`send_openai_chat_stream` with fragmented `tool_calls` assembly) + callback-based `axon-protocol` streaming (`send_stream_with_callback`), preserving trust tiers and honest cached-token usage provenance (11 tests).
   - L4.5 `soma-core`: In-memory runtime gateway config (`GET/POST /v1/gateway`, secrets never persisted to disk), `BridgeEvent::TurnDelta` live streaming, assistant reply ledger persistence, and bounded chronological paging (`GET /v1/sessions/{id}/records?before_seq=&limit=`).
   - Thin-View Studio UI: Pure-DOM Markdown/code/diff renderer with `Copy` button (zero `innerHTML`), `MAX_DOM_CARDS = 80` O(1) window with `Load Older History`, in-memory **Gateway** drawer (`OpenAI Compat` / `Ollama Local` / `Axon Protocol` presets), and verified zero-overflow responsive layout down to `848×800`.
5. **Real Agent Execution Loop (Done)**:
   - Sandboxed `LocalWorkspaceOps` (`crates/soma-core/src/workspace_ops.rs`): 5 built-in tools (`list_files`, `read_file`, `search_text`, `write_file`, `run_command`) implementing all 6 `axon-ops-adapter` traits, strict canonicalized path confinement, automatic `>4 KiB` output offloading to `ResultStore`, and pure-Rust unified diff preview (`build_unified_diff`).
   - Explicit Approval Gate: `Mutating` calls (`write_file`, `run_command`, including live OpenAI `tool_calls`) queue in `pending_approvals` and emit `ApprovalRequested` with unified diff — never mutating disk until explicitly approved (`POST /v1/sessions/{id}/approvals/{approval_id}`) (21 `soma-core` tests).
   - Dual-Surface Tool & Approval Flow: Studio **Tools** drawer + amber inline **Approval Cards** (`Approve & Execute` / `Reject`) and `soma-tui` header `PEND: N` badge + `/tools`, `/ls`, `/read`, `/grep`, `/approve`, `/reject` (9 `soma-tui` tests).
6. **Harness v3 Foundation & Full Parity (Done)**:
   - **Gateway Resilience & Multimodal**: Retry with exponential backoff + `Retry-After` (429/502/503/504, pre-delta only, `CancelToken`-aware), `reasoning_effort` / Anthropic `thinking.budget_tokens`, pure-Rust RFC 4648 base64 + redacted inline image blocks (max 8 MiB), plus `OpenaiResponses` (`/v1/responses`) and `GeminiNative` (`streamGenerateContent?alt=sse`) streaming adapters.
   - **Config, Rules & Per-Call Ledger**: Layered `.soma/config.json` (`env > workspace > user > default`) with `api_key_env` secret-leak guard and env auto-detection; `.soma/permissions.json` (`WorkspacePermissionRules`) with subcommand-split dangerous chaining interception; bounded 500-entry `CallUsageRecord` ledger + `UsageBreakdown` with honest `RealProviderReceipt` vs `SimulatedMockServer` separation.
   - **Checkpoints, Fork & Progressive Skills**: SHA-256 content-addressed `WorkspaceCheckpointStore` (`/rewind` with diff preview + `/fork`); multi-level `AGENTS.md`/`CLAUDE.md`, `SKILL.md` lightweight catalog + `load_skill`, and custom `.soma/commands/*.md` with `$ARGUMENTS` expansion.
   - **Remote HTTP MCP, Web Fetch & Sandbox**: Streamable HTTP/SSE `mcp.http.v1` client (`Mcp-Session-Id`), SSRF-hardened read-only `web_fetch` (256 KiB cap + HTML cleaner), `BackgroundProcessManager` (128 KiB ring buffers, process-tree stop, `Drop` cleanup), and honest OS sandbox probe (`windows_process_confined` with explicit `degraded_reason` on Windows).
   - **Headless Bench CLI & Stage-2 Seam**: `soma-core run` (`-p`, `--prompt-file`, `--output-format text|json|jsonl`, exit codes `0/2/3/4/5`, documented in `docs/headless-bench-adapter.md`) and strongly typed Stage-2 `AxonMissionRequest` / `AxonPoolRaceHints` DTOs in `crates/soma-core/src/engine.rs`.
   - **Dual Surfaces**: `soma-tui` (`/rewind`, `/fork`, `/usage`, `/skills`, `/rules`, `/bg`, `/attach`, `/model`, Usage Calls panel, expanded `/doctor`) and `soma-desktop` (zero-`innerHTML` pure DOM Token Calls, Checkpoints/Rewind/Fork, Skills/Rules/BG Processes panels, and image picker/paste).

7. **W2-B Autonomy Closing Loop (Done)**:
   - **`hooks.v2` Full Lifecycle**: Adds `session_start`, `user_prompt_submit`, `pre_compact`, `subagent_stop`, and `notification` (100% additive over `hooks.v1`), bounded `additional_context` (`<= 4 KiB`, `TrustTier::Tool` dynamic suffix), and `pre_tool_use` `updated_arguments` with mandatory policy + path containment + sandbox Fail-Closed re-validation.
   - **Self-Evolving Memory Auto-Loop**: Config-gated `auto_memory_recall` (default on, `max_hits <= 4`, `max_bytes <= 2048`) strictly injects verified entries into `dynamic_suffix_segments` with `SegmentKind::MemoryRecall` + `TrustTier::Tool` + `cacheable = false` (zero KV-Cache prefix drift), plus automatic `finalize_session_reflection` on consecutive tool failures / doom-loops and HTTP/CLI/UI `gate` / `promote` / `rollback`.
   - **Dual-Mode Autonomous Subagents**: Built-in `delegate_subagent`, `wait_subagent` (zero busy-polling `any`/`all`), `review_subagent_diff`, and `subagent_status` seamlessly prefer `:4771` `free_pool` when available and fall back to isolated in-process subagents (isolated git worktree + hard `owned_files` boundary for `writer`, `max_depth = 1` anti-recursion, `SubagentBudgetGuard`, inherited deny rules & sandbox).
   - **Full Headless CI / Pipe Runner (`soma-core run`)**: `stdin` pipe + `-p`, `--continue` / `--resume <id>`, `--worktree <name>`, in-memory `--allowed-tools` / `--disallowed-tools`, `--max-budget-usd` (deterministic exit `3`), and zero-dep `--json-schema` validation.
   - **Dual-End Autonomy UX**: 3-level approvals (`once`/`session`/`always`), Plan Review workflow, per-session `ModelTier` routing, pure-Rust LSP diagnostics probing (`/v1/lsp/status`), upgraded `soma-tui` (`[y]/[s]/[a]/[n]`, `[p]/[r]`, `/reflect`, `/tier`, expanded `/doctor`), and pure-DOM `soma-desktop` (zero `innerHTML`, zero CDN).

## Headless Runner Quick Start

```bash
cargo run --locked --offline -p soma-core -- run -p "dry check" --output-format json --permission-mode plan_only
git diff | cargo run --locked --offline -p soma-core -- run -p "Review high-risk changes" --output-format json --permission-mode plan_only
cargo test --test harness_v3_e2e --locked --offline
```
