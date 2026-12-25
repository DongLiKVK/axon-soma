# Headless CLI Runner & Benchmark Adapter (`soma-core run`)

`soma-core run` executes a single non-interactive turn of the Axon Soma runtime with deterministic exit codes, structured event streaming (`text`, `json`, `jsonl`), and zero-credential `plan_only` dry-run planning for CI and benchmark harnesses.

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

## Deterministic Exit Codes

| Exit Code | Constant | Meaning |
| --- | --- | --- |
| `0` | `EXIT_OK` | Turn completed successfully (including `plan_only` dry runs). |
| `2` | `EXIT_APPROVAL_BLOCKED` | Turn paused because one or more mutating tool calls require interactive approval. |
| `3` | `EXIT_LIMIT_EXCEEDED` | Turn exceeded `--timeout-secs`, `--max-rounds`, or budget limits. |
| `4` | `EXIT_GATEWAY_ERROR` | No LLM gateway configured (for non-`plan_only` runs) or upstream gateway/turn error. |
| `5` | `EXIT_CONFIG_ERROR` | Invalid CLI flags, missing/empty prompt, invalid `--permission-mode`, or malformed config. |

## Output Formats & Event Schema

### `text`
Prints the assistant response (or dry-run plan summary) on success, or a single-line `error (exit_code=<N>): <message>` on failure.

### `json`
Prints a single pretty-printed `HeadlessRunReport` object:

```json
{
  "ok": true,
  "exit_code": 0,
  "dry_run": false,
  "session_id": "bench-task-001",
  "model_id": "gpt-4o-mini",
  "permission_mode": "safe_auto",
  "output_text": "All tests pass.",
  "events": [
    {
      "event": "turn_start",
      "timestamp_ms": 1760000000000,
      "session_id": "bench-task-001",
      "payload": {
        "dry_run": false,
        "model_id": "gpt-4o-mini",
        "permission_mode": "safe_auto",
        "prompt_bytes": 42
      }
    },
    {
      "event": "final",
      "timestamp_ms": 1760000001234,
      "session_id": "bench-task-001",
      "payload": {
        "ok": true,
        "exit_code": 0,
        "dry_run": false
      }
    }
  ]
}
```

### `jsonl`
Emits one compact JSON object per line (`HeadlessEvent` with `event`, `timestamp_ms`, `session_id`, `payload`).

Event kinds:
- `turn_start`: Emitted when the turn starts (`dry_run`, `model_id`, `permission_mode`, `prompt_bytes`).
- `tool_call`: Emitted when a tool call is proposed (`call_id`, `tool_name`, `access_mode`, `arguments_preview`).
- `tool_result`: Emitted when a tool finishes (`call_id`, `tool_name`, `ok`, `output_preview`, `offloaded_handle`, `has_diff`).
- `compaction`: Emitted on context compaction start/finish (`phase`, `compaction_id`, `turn_index`, `trigger_reason`/`status`).
- `usage_call`: Emitted when provider usage is recorded (`turn_index`, `usage`).
- `final`: Terminal event emitted for every run (including dry runs and errors) containing `ok`, `exit_code`, `dry_run`, and either `plan`/`output_text`/`usage` or `error`.

## `plan_only` Dry-Check Behavior

When **no gateway is configured** (no provider API key in environment and no gateway in `.soma/config.json`) **and** `--permission-mode plan_only` is set:
- `soma-core run` automatically executes `submit_turn` with `dry_run: true`.
- Full L3 context assembly and prompt planning run locally without making any network calls.
- The process exits with code `0`, sets `"dry_run": true`, and emits a `final` event containing prompt plan metadata (`plan_id`, `prefix_sha256`, `prefix_bytes`, `plan_fingerprint`, segment counts, and active tool count).
- For any other permission mode without a configured gateway, `soma-core run` exits deterministically with code `4` (`EXIT_GATEWAY_ERROR`).

## Benchmark Harness Integration Examples

### 1. CI / Zero-Key Smoke Check (`plan_only` dry run)

```bash
soma-core run \
  --workspace ./repo \
  --data-dir /tmp/soma-ci \
  --permission-mode plan_only \
  --no-engine \
  --output-format jsonl \
  -p "Inspect the workspace and outline a test plan."
```

### 2. Hugging Face `headless-harness-bench` Adapter

Invoke `soma-core run` from a benchmark adapter script with `jsonl` tracing and explicit round/timeout budgets:

```bash
OPENAI_API_KEY="$OPENAI_API_KEY" \
soma-core run \
  --workspace "$TASK_REPO_DIR" \
  --data-dir "$TASK_ARTIFACTS_DIR/.soma" \
  --session "$TASK_ID" \
  --permission-mode auto_edit \
  --model "${SOMA_BENCH_MODEL:-gpt-4o-mini}" \
  --max-rounds 30 \
  --timeout-secs 300 \
  --no-engine \
  --output-format jsonl \
  --prompt-file "$TASK_PROMPT_FILE" \
  > "$TASK_ARTIFACTS_DIR/trace.jsonl"
```

Inspect `$?` in the adapter:
- `0`: completed — proceed to benchmark grading.
- `2`: approval blocked — record policy block in harness metrics (check `--permission-mode`).
- `3`: timeout or round/budget limit exceeded — record limit exhaustion.
- `4`: gateway/provider failure — eligible for harness retry.
- `5`: adapter configuration error — fail fast.

### 3. Terminal-Bench Style Stdin Pipe

```bash
cat instruction.md | soma-core run \
  --workspace /workspace \
  --data-dir /tmp/soma-tb \
  --permission-mode auto_edit \
  --max-rounds 40 \
  --timeout-secs 600 \
  --no-engine \
  --output-format json \
  --prompt-file - \
  > /tmp/soma-tb/report.json
```
