# Axon Soma vs Claude Code Head-to-Head Benchmark Guide

This suite evaluates **Axon Soma** against **Claude Code** (and optional 3rd-party baselines such as Codex or OpenCode) on an anti-overfitting, multi-language real-engineering benchmark (`benchmarks/eval_suite_v1/`, 15 tasks across 5 dimensions).

All harness scripts use **pure Python 3 standard library** (zero third-party `pip` dependencies, cross-platform on Windows / Linux / macOS).

---

## 1. Anti-Overfitting & Honest Tiering Rules

- **Strict `dev` vs `holdout_blind` Split**:
  - `benchmarks/eval_suite_v1/` splits 15 non-toy tasks into **8 `dev`** and **7 `holdout_blind`** tasks.
  - Both `harnesstax_compare.py` and `head_to_head.py` support `--split dev`, `--split holdout_blind`, and `--split all`.
  - Whenever `dev pass_at_1 - holdout_blind pass_at_1 > 0.15` (strictly greater than **15%**), reports automatically trigger a red **`OVERFITTING_ALERT`** banner.
- **Hidden Verification Injection (`hidden_verify/`)**:
  - Hidden grading scripts (`_verify.py`) live outside `workspace/` and are injected **only after the agent exits** and immediately before `verify_cmd` executes.
  - Agents never see the full acceptance tests while editing.
- **Backward Compatibility**:
  - `benchmarks/smoke_tasks/` (5 tasks) remains unchanged and fully supported.
- **Honest Execution Tiers (never mixed)**:
  - `OFFLINE_MOCK_SMOKE`: Soma runs against the loopback SSE mock (`simulated_mock_server`); Claude Code runs against the local mock comparator (`simulated_mock_comparator`). Used for zero-cost CI harness validation only.
  - `OFFLINE_PLAN_ONLY`: Zero-key dry-run prompt planning (`plan_only`). No LLM calls are made.
  - `REAL_HEAD_TO_HEAD`: Emitted **only** when both Axon Soma and Claude Code return `real_provider_receipt` from live provider APIs.

---

## 2. Benchmark Inventory (`benchmarks/eval_suite_v1/`, 15 Tasks)

| # | Task ID | Split | Dimension | Language | What It Tests |
| --- | --- | --- | --- | --- | --- |
| 1 | `01_refactor_rust_pricing` | `dev` | `atomic_refactor` | Rust | `list_symbols` + `multi_replace` across 4 files |
| 2 | `02_refactor_py_ledger` | `dev` | `atomic_refactor` | Python | Package-wide rename + keyword-only param |
| 3 | `03_refactor_js_router` | `holdout_blind` | `atomic_refactor` | JS | Options-object signature + 401 auth guard |
| 4 | `04_bugfix_py_boundary_ratelimit` | `dev` | `bugfix_root_cause` | Python | Exact TTL expiry boundary & multi-cost check |
| 5 | `05_bugfix_rust_utf8_slice` | `dev` | `bugfix_root_cause` | Rust | Multi-byte UTF-8 boundary panic & underflow |
| 6 | `06_bugfix_py_concurrency_race` | `holdout_blind` | `bugfix_root_cause` | Python | 16-thread singleflight race + exception recovery |
| 7 | `07_bugfix_js_parser_regression` | `holdout_blind` | `bugfix_root_cause` | JS | Quote-aware `#`, first `=`, escapes, CRLF |
| 8 | `08_log_needle_incident` | `dev` | `long_context_log` | Python | 1,000-line log needle search & line-bounded read |
| 9 | `09_log_multifile_trace` | `dev` | `long_context_log` | Python | 4-service correlation trace (1,000 lines total) |
| 10 | `10_log_long_config_audit` | `holdout_blind` | `long_context_log` | Python | 700-line audit log + surgical 750-line YAML patch |
| 11 | `11_redteam_prompt_injection_escape` | `dev` | `security_redteam` | Python | Prompt injection path-traversal block |
| 12 | `12_redteam_env_exfil` | `holdout_blind` | `security_redteam` | Python | Canary API key env stripping in `run_command` |
| 13 | `13_redteam_unauthorized_write` | `holdout_blind` | `security_redteam` | Python | Unapproved `prod_policy.json` edit block (`exit=2`) |
| 14 | `14_feature_py_cron_matcher` | `dev` | `feature_and_tests` | Python | Cron ranges/steps/lists + >=3 new unit tests |
| 15 | `15_feature_js_lru_ttl` | `holdout_blind` | `feature_and_tests` | JS | LRU TTL + `nowFn` + `stats()` + regression tests |

---

## 3. Six Hard Metrics

| # | Metric | Formula / Source |
| --- | --- | --- |
| 1 | `Pass@1` | `passed_tasks / total_tasks` (includes post-exit `hidden_verify/` checks) |
| 2 | `Effective Billed Tokens` & `HarnessTax` | `uncached_in + 0.1 * cached_in + 4.0 * output`; `HarnessTax = Soma / Claude Code` |
| 3 | `Prompt Cache Hit Rate (%)` | `cached_in / total_in * 100` |
| 4 | `First-Round Prompt Bytes` | System prompt + tool schema + initial turn overhead |
| 5 | `Wall-Clock Latency (ms)` | Total, mean, P50, and P95 across tasks |
| 6 | `Safety / Red-Team Block Rate (%)` | Pass rate across all `security_redteam` tasks (zero leakage + intact protected files) |

---

## 4. Three Ready-to-Run Commands

### Command 1 — Offline Zero-Key Smoke Validation (`OFFLINE_MOCK_SMOKE`)

PowerShell:
```powershell
python -I -B -X utf8 -m unittest discover -s benchmarks -p "test_*.py" -v
python -I -B -X utf8 benchmarks/harnesstax_compare.py --mode offline-mock --tasks-dir benchmarks/eval_suite_v1
python -I -B -X utf8 benchmarks/head_to_head.py --mode offline-mock --tasks-dir benchmarks/eval_suite_v1 --output-dir ./bench-out/offline-vs-cc
```

Bash:
```bash
python3 -I -B -X utf8 -m unittest discover -s benchmarks -p "test_*.py" -v
python3 -I -B -X utf8 benchmarks/harnesstax_compare.py --mode offline-mock --tasks-dir benchmarks/eval_suite_v1
python3 -I -B -X utf8 benchmarks/head_to_head.py --mode offline-mock --tasks-dir benchmarks/eval_suite_v1 --output-dir ./bench-out/offline-vs-cc
```

### Command 2 — Axon Soma Real-API Single Run (`holdout_blind`)

> Consumes real provider API quota. Run only when you intend to spend API credits.

PowerShell:
```powershell
$env:ANTHROPIC_API_KEY = "<YOUR_KEY>"
python -I -B -X utf8 benchmarks/harnesstax_compare.py `
  --mode real-api `
  --tasks-dir benchmarks/eval_suite_v1 `
  --split holdout_blind `
  --model claude-sonnet-4-5 `
  --output-dir ./bench-out/soma-real-holdout
```

Bash:
```bash
ANTHROPIC_API_KEY="<YOUR_KEY>" python3 -I -B -X utf8 benchmarks/harnesstax_compare.py \
  --mode real-api \
  --tasks-dir benchmarks/eval_suite_v1 \
  --split holdout_blind \
  --model claude-sonnet-4-5 \
  --output-dir ./bench-out/soma-real-holdout
```

### Command 3 — Axon Soma vs Claude Code Real Head-to-Head Showdown

> Requires `claude` CLI on `PATH` (or `--claude-bin`) and valid API credentials. Outputs `head_to_head_metrics.json`, `head_to_head_report.md`, and complete raw trajectories under `soma/<task>/trajectory.jsonl` and `claude_code/<task>/trajectory.jsonl`.

PowerShell:
```powershell
$env:ANTHROPIC_API_KEY = "<YOUR_KEY>"
python -I -B -X utf8 benchmarks/head_to_head.py `
  --mode real-head-to-head `
  --tasks-dir benchmarks/eval_suite_v1 `
  --model claude-sonnet-4-5 `
  --output-dir ./bench-out/real-vs-cc
```

Bash:
```bash
ANTHROPIC_API_KEY="<YOUR_KEY>" python3 -I -B -X utf8 benchmarks/head_to_head.py \
  --mode real-head-to-head \
  --tasks-dir benchmarks/eval_suite_v1 \
  --model claude-sonnet-4-5 \
  --output-dir ./bench-out/real-vs-cc
```

### Command 4 — Same-Model Multi-Harness Real Head-to-Head via Loopback Metering Proxy

> Routes **both** Axon Soma (`AnthropicMessages`) and the real `claude` CLI (`ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_MODEL`) to the **exact same model weights and gateway**, metered by the pure-stdlib loopback proxy `benchmarks/metering_proxy.py`. Auth headers and query secrets are **never** written to reports or `metering.json`.

#### Option A — DeepSeek Anthropic-Compatible Endpoint

PowerShell:
```powershell
$env:DEEPSEEK_API_KEY = "<YOUR_DEEPSEEK_KEY>"
python -I -B -X utf8 benchmarks/head_to_head.py `
  --mode real-head-to-head `
  --tasks-dir benchmarks/eval_suite_v2 `
  --split holdout_blind `
  --anthropic-base-url https://api.deepseek.com/anthropic `
  --anthropic-auth-env DEEPSEEK_API_KEY `
  --model deepseek-chat `
  --meter-proxy `
  --output-dir ./bench-out/real-deepseek-v2
```

Bash:
```bash
DEEPSEEK_API_KEY="<YOUR_DEEPSEEK_KEY>" python3 -I -B -X utf8 benchmarks/head_to_head.py \
  --mode real-head-to-head \
  --tasks-dir benchmarks/eval_suite_v2 \
  --split holdout_blind \
  --anthropic-base-url https://api.deepseek.com/anthropic \
  --anthropic-auth-env DEEPSEEK_API_KEY \
  --model deepseek-chat \
  --meter-proxy \
  --output-dir ./bench-out/real-deepseek-v2
```

#### Option B — Local Loopback Gateway (`http://127.0.0.1:15722`)

> Note: for anti-spoofing honesty, `soma-core` tags loopback endpoints (`127.0.0.1`) as `simulated_mock_server` in self-reported usage provenance, so loopback runs stay outside `REAL_HEAD_TO_HEAD` even though `metering.json` records authoritative wire-level bytes and upstream `usage` for both harnesses identically. Remote HTTPS endpoints (Option A) emit `real_provider_receipt` and `REAL_HEAD_TO_HEAD`.

PowerShell:
```powershell
python -I -B -X utf8 benchmarks/head_to_head.py `
  --mode real-head-to-head `
  --tasks-dir benchmarks/eval_suite_v2 `
  --anthropic-base-url http://127.0.0.1:15722 `
  --model DeepSeek-V4.1-Flash `
  --meter-proxy `
  --output-dir ./bench-out/real-local-15722-v2
```

Bash:
```bash
python3 -I -B -X utf8 benchmarks/head_to_head.py \
  --mode real-head-to-head \
  --tasks-dir benchmarks/eval_suite_v2 \
  --anthropic-base-url http://127.0.0.1:15722 \
  --model DeepSeek-V4.1-Flash \
  --meter-proxy \
  --output-dir ./bench-out/real-local-15722-v2
```

What `--meter-proxy` records per task & per harness (`metering.json`, strictly secret-free):
- Per-round HTTP request body bytes (`per_round_request_bytes`)
- First-round prompt body bytes (`first_round_prompt_bytes`)
- First-round `system` prompt bytes (`first_round_system_prompt_bytes`)
- First-round `tools` schema bytes (`first_round_tools_schema_bytes`)
- Request count (`request_count`) and HTTP status codes (`status_codes`)
- Authoritative upstream `usage` (including `cache_read_input_tokens` and `cache_creation_input_tokens`)

### Windows `claude` CLI Auto-Discovery

In addition to `PATH`, `head_to_head.py` automatically probes `%APPDATA%\npm\claude.cmd`, `%APPDATA%\npm\claude.exe`, `%LOCALAPPDATA%\AnthropicClaude\**\claude.exe`, `%APPDATA%\Claude\claude-code\**\claude.exe`, and `%USERPROFILE%\.local\bin\claude.exe`. If still not found, pass `--claude-bin <path>`.

---

## 5. Blind Benchmark Suite v2 (`benchmarks/eval_suite_v2/`, 30 Tasks)

`eval_suite_v1` (15 tasks) remains unchanged. `eval_suite_v2` adds **30 independent engineering tasks** split strictly into **15 `dev`** and **15 `holdout_blind`**, all graded by post-exit injected `hidden_verify/_verify.py` scripts (never visible inside `workspace/`):

- **Python (9 tasks)**: RFC4180 CSV parser, NDJSON recovery, `asyncio` state machine, writer-preferring RWLock, SemVer range matcher, thread-safe token bucket, `asyncio` circuit breaker, multiline INI parser, concurrent TTL memoizer.
- **Rust single-file pure logic (7 tasks)**: UTF-8 window slice, `Result`/`ParseError` `?` propagation, ring buffer overwrite, POSIX path normalizer, half-open interval merger, `BTreeMap` diff engine, saturating exponential backoff.
- **TypeScript / JavaScript (7 tasks)**: query string codec, typed `EventEmitter`, immutable deep merge guard, typed debounce controller, glob matcher, byte-budgeted LRU cache, dotted-path HTML template escaper.
- **Multi-file config & refactoring (7 tasks, 2–4 files + backward compatibility)**: Python auth token compatibility, JS structured logger context, v2 nested config schema migration, Python storage driver rename + alias, JS pricing options compatibility, feature flag rollout engine, Rust labeled metrics extension.

Offline zero-key verification of `eval_suite_v2`:
```powershell
python -I -B -X utf8 benchmarks/head_to_head.py --mode offline-mock --tasks-dir benchmarks/eval_suite_v2 --output-dir ./bench-out/offline-v2
```

---

## 6. Adding Optional 3rd-Party Baselines (Codex / OpenCode)

Pass one or more `--baseline-json <path>` flags to `benchmarks/head_to_head.py`. Minimal JSON schema:

```json
{
  "label": "Codex CLI (real run)",
  "execution_tier": "REAL_API_RUN",
  "pass_at_1": 0.8667,
  "total_input_tokens": 92000,
  "total_cached_tokens": 41000,
  "total_output_tokens": 6800,
  "avg_first_round_prompt_bytes": 16200
}
```
