# Headless CLI Runner & Benchmark Adapter (`soma-core run`)

`soma-core run` executes a single non-interactive turn of the Axon Soma runtime with deterministic exit codes, structured event streaming (`text`, `json`, `jsonl`), machine-readable HarnessTax metrics, and zero-credential `plan_only` dry-run planning for CI and benchmark harnesses.

## CLI Flags

| Flag | Default | Description |
| --- | --- | --- |
| `-p, --prompt <TEXT>` | _none_ | Inline prompt text. Mutually exclusive with `--prompt-file`. |
| `--prompt-file <PATH\|->` | _none_ | Read prompt from a UTF-8 file, or `-` to read from `stdin`. |
| `--workspace <DIR>` | current dir | Sandboxed workspace root exposed to workspace tools. |
| `--data-dir <DIR>` | `.soma` | Persistent directory for session ledgers, traces, and memory. |
| `--session <ID>` | generated UUID | Explicit session ID (`[A-Za-z0-9_-]+`); resumes if already present. |
| `--permission-mode <MODE>` | config / `safe_auto` | One of `plan_only`, `safe_auto`, `auto_edit`, `ask_all`. |
| `--model <MODEL>` | config default | Overrides the active gateway model identifier. |
| `--max-rounds <N>` | config / `30` | Maximum automatic tool-call rounds (`1..=100`). |
| `--timeout-secs <SECS>` | `120` | Wall-clock timeout in seconds for the turn. |
| `--output-format <FMT>` | `text` | Output format: `text`, `json`, or `jsonl`. |
| `--no-engine` | `false` | Disable connecting to the local `axon-rs` compute engine. |
| `--continue` | `false` | Resume the most recently modified session stored in `--data-dir`. Mutually exclusive with `--resume` and `--session`. |
| `--resume <ID>` | _none_ | Resume an existing persisted session by ID (fails with exit `5` if not found). |
| `--worktree <NAME>` | _none_ | Run inside an isolated git worktree on branch `soma-ci/<NAME>`, emitting `worktree` diff summary in the report. |
| `--allowed-tools <LIST>` | _all_ | Comma-separated allowlist of permitted tool names (applied in-memory without modifying `.soma/permissions.json`). |
| `--disallowed-tools <LIST>` | _none_ | Comma-separated denylist of blocked tool names (applied in-memory without modifying `.soma/permissions.json`). |
| `--max-budget-usd <F64>` | _none_ | Hard spending cap in USD for this run (priced via `axon_budget::ModelPricingCatalog::builtin()`; returns exit `3` when exceeded). |
| `--json-schema <PATH>` | _none_ | Validate final assistant output (raw JSON or fenced `` ```json `` block) against a Draft-7 subset JSON Schema file. |

## Piped `stdin` + `-p` Combination

When non-TTY `stdin` is piped alongside `-p` / `--prompt` (e.g. `git diff | soma-core run -p "审查高危变更"`), `soma-core run` reads up to `128 KiB` of UTF-8-safe input and wraps it ahead of the prompt inside a `<piped_stdin_context bytes="..." truncated="...">...</piped_stdin_context>` block. When neither `-p` nor `--prompt-file` is passed and piped `stdin` is non-empty, `stdin` is used directly as the prompt.

## Deterministic Exit Codes

| Exit Code | Constant | Meaning |
| --- | --- | --- |
| `0` | `EXIT_OK` | Turn completed successfully (including `plan_only` dry runs). |
| `2` | `EXIT_APPROVAL_BLOCKED` | Turn paused because one or more mutating tool calls require interactive approval. |
| `3` | `EXIT_LIMIT_EXCEEDED` | Turn exceeded `--timeout-secs`, `--max-rounds` (including unexecuted trailing tool calls), doom-loop guard, or budget limits. |
| `4` | `EXIT_GATEWAY_ERROR` | No LLM gateway configured (for non-`plan_only` runs) or upstream gateway/turn error. |
| `5` | `EXIT_CONFIG_ERROR` | Invalid CLI flags, missing/empty prompt, invalid `--permission-mode`, or malformed config. |

## Honest `usage_provenance` Labels

Every `HeadlessRunReport` and `final` event records `harness_tax.usage_provenance`:

| Value | Meaning |
| --- | --- |
| `plan_only` | Zero-key dry-run planning; no network or LLM call was made. |
| `simulated_mock_server` | Endpoint is loopback (`127.0.0.1`, `::1`, `0.0.0.0`, `localhost`, `*.localhost`), uses a mock provider ID, or was tagged via `SOMA_USAGE_PROVENANCE=simulated_mock_server`. |
| `estimated_unavailable` | Provider did not supply billing receipts or was tagged `estimated_unavailable`. |
| `real_provider_receipt` | External live provider receipt only. **Loopback/mock endpoints cannot spoof this label** even if `SOMA_USAGE_PROVENANCE=real_provider_receipt` is set. |
| `none` | Run exited before configuring a gateway or executing any model call. |

## Output Formats & Event Schema

### `text`
Prints the assistant response (or dry-run plan summary) on success, or a single-line `error (exit_code=<N>): <message>` on failure.

### `json`
Prints a single pretty-printed `HeadlessRunReport` object including an optional `harness_tax` summary (backward-compatible with legacy consumers that omit `harness_tax`):

```json
{
  "ok": true,
  "exit_code": 0,
  "dry_run": false,
  "session_id": "bench-task-001",
  "model_id": "gpt-4o-mini",
  "permission_mode": "auto_edit",
  "output_text": "All tests pass.",
  "harness_tax": {
    "total_rounds": 3,
    "first_round_prompt_bytes": 6842,
    "first_round_prefix_bytes": 6720,
    "first_round_prefix_sha256": "<64-hex>",
    "first_round_plan_fingerprint": "<64-hex>",
    "active_tool_count": 11,
    "input_tokens": 3720,
    "cached_tokens": 2230,
    "output_tokens": 62,
    "cache_hit_rate_pct": 59.94623655913978,
    "usage_provenance": "simulated_mock_server",
    "tool_call_count": 2,
    "tool_failure_count": 0,
    "wall_clock_ms": 215
  },
  "events": []
}
```

### `jsonl`
Emits one compact JSON object per line (`HeadlessEvent` with `event`, `timestamp_ms`, `session_id`, `payload`).

Event kinds:
- `turn_start`: Emitted when the turn starts (`dry_run`, `model_id`, `permission_mode`, `prompt_bytes`).
- `prompt_plan`: Emitted for each compiled prompt plan (`turn_index`, `plan_id`, `prefix_sha256`, `prefix_bytes`, `compacted`, `folded_segments`).
- `tool_call`: Emitted when a tool call is proposed (`call_id`, `tool_name`, `access_mode`, `arguments_preview`).
- `tool_result`: Emitted when a tool finishes (`call_id`, `tool_name`, `ok`, `output_preview`, `offloaded_handle`, `has_diff`).
- `compaction`: Emitted on context compaction start/finish (`phase`, `compaction_id`, `turn_index`, `trigger_reason`/`status`).
- `usage_call`: Authoritative per-call usage record (emitted once per LLM call, never duplicated).
- `turn_round_completed`: Round completion marker with round receipt (`turn_index`, `usage`).
- `turn_failed`: Emitted if the turn loop emits a failure event (`turn_index`, `error`).
- `final`: Terminal event emitted for **every** run (including dry runs, blocks, timeouts, and errors) containing `ok`, `exit_code`, `dry_run`, `harness_tax`, and either `plan`/`output_text`/`usage` or `error`.

## `plan_only` Dry-Check Behavior

When **no gateway is configured** and `--permission-mode plan_only` is set:
- `soma-core run` executes `submit_turn` with `dry_run: true`.
- Full L3 context assembly and prompt planning run locally with zero network calls.
- Exits `0` with `dry_run: true`, `harness_tax.usage_provenance: "plan_only"`, and prompt plan metadata (`plan_id`, `prefix_sha256`, `prefix_bytes`, `plan_fingerprint`, `active_tools`).
- Any other permission mode without a configured gateway exits deterministically with code `4` (`EXIT_GATEWAY_ERROR`).

## Benchmark Suite (`benchmarks/`)

Pure Python 3 standard library scripts (zero third-party dependencies):

- `benchmarks/harbor_soma_adapter.py`: Harbor / Terminal-Bench compatible single-task adapter. Invokes `soma-core run --output-format jsonl --no-engine`, parses exit codes `0/2/3/4/5`, runs optional `--verify-cmd`, and writes `trajectory.jsonl` + `metrics.json`.
- `benchmarks/harnesstax_compare.py`: Batch suite runner and HarnessTax comparator (Soma vs `pi_4tool` and `opencode` reference templates, or a measured `--baseline-metrics` JSON). Writes `metrics.json` + `report.md` with an explicit execution tier banner (`OFFLINE_MOCK_SMOKE` / `OFFLINE_PLAN_ONLY` vs `REAL_API_RUN`).
- `benchmarks/smoke_tasks/`: 5 self-contained local coding benchmark tasks (`01_read_version`, `02_search_symbol`, `03_edit_bugfix`, `04_test_verify`, `05_permission_block`).

## Quickstart Commands

### Real-Model First Run (copy-pasteable)

```bash
OPENAI_API_KEY="$OPENAI_API_KEY" python benchmarks/harbor_soma_adapter.py \
  --task-id soma-first-real-run \
  --workspace ./path/to/repo \
  --artifacts-dir ./bench-out/first-real-run \
  --permission-mode auto_edit \
  --model gpt-4o-mini \
  --max-rounds 30 \
  --timeout-secs 300 \
  --instruction "Inspect the repository and explain how tests are executed."
```

### HarnessTax Comparison Suite (copy-pasteable)

Offline zero-key mock smoke (5/5 tasks via loopback SSE, tagged `simulated_mock_server`):

```bash
python benchmarks/harnesstax_compare.py \
  --mode offline-mock \
  --tasks-dir benchmarks/smoke_tasks \
  --output-dir /tmp/soma-harnesstax-smoke
```

Real API run (requires provider API key in environment; only labeled `REAL_API_RUN` when every call returns `real_provider_receipt`):

```bash
OPENAI_API_KEY="$OPENAI_API_KEY" python benchmarks/harnesstax_compare.py \
  --mode real-api \
  --model gpt-4o-mini \
  --tasks-dir benchmarks/smoke_tasks \
  --output-dir /tmp/soma-harnesstax-real
```
