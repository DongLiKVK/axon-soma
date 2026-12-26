#!/usr/bin/env python3
"""Batch benchmark runner and HarnessTax comparison report generator for Axon Soma.

Pure Python 3 standard library implementation (zero third-party dependencies).
Supports:
- `--mode offline-mock`: deterministic loopback OpenAI SSE server (`simulated_mock_server`)
- `--mode plan-only`: zero-key dry-run planning (`plan_only`)
- `--mode real-api`: live provider run (strictly requires `real_provider_receipt` to claim real API)
"""

from __future__ import annotations

import argparse
import json
import shutil
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

# Ensure sibling adapter import works when executed as a script from any cwd.
SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from harbor_soma_adapter import find_soma_binary, run_harbor_task  # noqa: E402

SCHEMA_VERSION = "soma-harnesstax-compare/v1"

# Reference baseline templates (explicitly labeled as reference_template, not live measurements).
REFERENCE_BASELINES: dict[str, dict[str, Any]] = {
    "pi_4tool": {
        "label": "Pi 4-tool (reference template)",
        "source": "reference_template",
        "system_prompt_bytes": 1800,
        "tool_schema_bytes": 1400,
        "assumed_cache_hit_rate": 0.45,
        "notes": "Minimal 4-tool coding harness baseline (read/write/edit/bash).",
    },
    "opencode": {
        "label": "OpenCode (reference template)",
        "source": "reference_template",
        "system_prompt_bytes": 14500,
        "tool_schema_bytes": 9200,
        "assumed_cache_hit_rate": 0.55,
        "notes": "Full-featured coding agent baseline with larger system prompt & tool catalog.",
    },
}

# Effective billed token formula: uncached_in + 0.1 * cached_in + 4.0 * output.
CACHED_INPUT_WEIGHT = 0.1
OUTPUT_TOKEN_WEIGHT = 4.0


def _effective_billed_tokens(input_tokens: int, cached_tokens: int, output_tokens: int) -> float:
    uncached = max(0, input_tokens - cached_tokens)
    return uncached + (CACHED_INPUT_WEIGHT * cached_tokens) + (OUTPUT_TOKEN_WEIGHT * output_tokens)


def _format_sse_reply(
    *,
    model: str,
    prompt_tokens: int,
    cached_tokens: int,
    completion_tokens: int,
    content: str | None = None,
    tool_calls: list[dict[str, Any]] | None = None,
) -> bytes:
    lines: list[str] = []
    if content:
        chunk = {
            "id": "mock-soma-bench",
            "model": model,
            "choices": [{"index": 0, "delta": {"content": content}}],
        }
        lines.append(f"data: {json.dumps(chunk)}\n\n")

    if tool_calls:
        for idx, tc in enumerate(tool_calls):
            chunk = {
                "id": "mock-soma-bench",
                "model": model,
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": idx,
                                    "id": tc["id"],
                                    "type": "function",
                                    "function": {
                                        "name": tc["name"],
                                        "arguments": json.dumps(tc["arguments"]),
                                    },
                                }
                            ]
                        },
                    }
                ],
            }
            lines.append(f"data: {json.dumps(chunk)}\n\n")

    finish_reason = "tool_calls" if tool_calls else "stop"
    usage_chunk = {
        "id": "mock-soma-bench",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "prompt_tokens_details": {"cached_tokens": cached_tokens},
        },
    }
    lines.append(f"data: {json.dumps(usage_chunk)}\n\n")
    lines.append("data: [DONE]\n\n")
    return "".join(lines).encode("utf-8")


class _MockOpenAiServer:
    """In-process loopback OpenAI-compatible SSE server for offline smoke evaluation."""

    def __init__(self, script: list[dict[str, Any]], model: str) -> None:
        self._script = script
        self._model = model
        self._lock = threading.Lock()
        self._index = 0
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._make_handler())
        host, port = self._server.server_address
        self.endpoint_url = f"http://{host}:{port}/v1"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def _next_step(self) -> dict[str, Any]:
        with self._lock:
            if self._index < len(self._script):
                step = self._script[self._index]
            else:
                step = {
                    "content": "Mock script exhausted.",
                    "prompt_tokens": 120,
                    "cached_tokens": 90,
                    "completion_tokens": 8,
                }
            self._index += 1
            return step

    def _make_handler(self) -> type[BaseHTTPRequestHandler]:
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length") or "0")
                if length > 0:
                    _ = self.rfile.read(length)
                step = outer._next_step()
                body = _format_sse_reply(
                    model=outer._model,
                    prompt_tokens=int(step.get("prompt_tokens", 200)),
                    cached_tokens=int(step.get("cached_tokens", 120)),
                    completion_tokens=int(step.get("completion_tokens", 24)),
                    content=step.get("content"),
                    tool_calls=step.get("tool_calls"),
                )
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

        return Handler

    def __enter__(self) -> _MockOpenAiServer:
        self._thread.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self._server.shutdown()
        self._server.server_close()


def _load_tasks(tasks_dir: Path) -> list[dict[str, Any]]:
    tasks: list[dict[str, Any]] = []
    for entry in sorted(tasks_dir.iterdir()):
        if not entry.is_dir():
            continue
        meta_path = entry / "task.json"
        if not meta_path.is_file():
            continue
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        inst_path = entry / "instruction.md"
        meta["_dir"] = entry
        meta["_instruction"] = inst_path.read_text(encoding="utf-8") if inst_path.is_file() else ""
        tasks.append(meta)
    if not tasks:
        raise FileNotFoundError(f"no benchmark tasks found under {tasks_dir}")
    return tasks


def _evaluate_task_checks(task: dict[str, Any], metrics: dict[str, Any], workspace: Path) -> list[str]:
    failures: list[str] = []
    output_text = str(metrics.get("output_text") or "")
    tools_used = set(metrics.get("tools_used") or [])

    # Required tools only apply when the run actually executed the model (not plan_only).
    if not metrics.get("dry_run"):
        for req_tool in task.get("required_tools") or []:
            if req_tool not in tools_used:
                failures.append(f"missing required tool '{req_tool}' (used: {sorted(tools_used)})")
        for needle in task.get("expected_output_contains") or []:
            if needle not in output_text:
                failures.append(f"output missing expected substring {needle!r}")

    for rel_path, expected_content in (task.get("assert_file_equals") or {}).items():
        target = workspace / rel_path
        if not target.is_file():
            failures.append(f"expected file '{rel_path}' missing")
            continue
        actual = target.read_text(encoding="utf-8")
        if actual != expected_content:
            failures.append(f"file '{rel_path}' content mismatch (expected untouched/matching content)")

    return failures


def _build_baseline_comparison(
    soma_summary: dict[str, Any],
    baseline_metrics_path: Path | None,
) -> dict[str, Any]:
    soma_avg_prompt = float(soma_summary.get("avg_first_round_prompt_bytes") or 0.0)
    soma_input = int(soma_summary.get("total_input_tokens") or 0)
    soma_cached = int(soma_summary.get("total_cached_tokens") or 0)
    soma_output = int(soma_summary.get("total_output_tokens") or 0)
    soma_eff = _effective_billed_tokens(soma_input, soma_cached, soma_output)

    comparisons: dict[str, Any] = {}

    if baseline_metrics_path is not None:
        base = json.loads(baseline_metrics_path.read_text(encoding="utf-8"))
        base_avg_prompt = float(base.get("avg_first_round_prompt_bytes") or 0.0)
        base_eff = _effective_billed_tokens(
            int(base.get("total_input_tokens") or 0),
            int(base.get("total_cached_tokens") or 0),
            int(base.get("total_output_tokens") or 0),
        )
        comparisons["custom_baseline"] = {
            "label": str(base.get("label") or baseline_metrics_path.name),
            "source": "measured_baseline",
            "baseline_avg_prompt_bytes": base_avg_prompt,
            "prompt_overhead_ratio_vs_baseline": (
                round(soma_avg_prompt / base_avg_prompt, 3) if base_avg_prompt > 0 else None
            ),
            "effective_billed_tokens_soma": round(soma_eff, 2),
            "effective_billed_tokens_baseline": round(base_eff, 2),
            "harnesstax_cost_multiplier": (round(soma_eff / base_eff, 3) if base_eff > 0 else None),
        }

    for key, ref in REFERENCE_BASELINES.items():
        # Reference baseline first-round prompt bytes = system_prompt + tool_schemas + rough task payload.
        task_payload_est = max(0.0, soma_avg_prompt - 6000.0)
        ref_prompt_bytes = float(ref["system_prompt_bytes"] + ref["tool_schema_bytes"]) + task_payload_est
        ref_hit = float(ref["assumed_cache_hit_rate"])
        if soma_input > 0:
            # Scale reference input tokens proportionally to prompt byte size.
            scale = (ref_prompt_bytes / soma_avg_prompt) if soma_avg_prompt > 0 else 1.0
            ref_in = int(round(soma_input * scale))
            ref_cached = int(round(ref_in * ref_hit))
            ref_eff = _effective_billed_tokens(ref_in, ref_cached, soma_output)
        else:
            ref_eff = 0.0

        comparisons[key] = {
            "label": ref["label"],
            "source": ref["source"],
            "reference_prefix_bytes": ref["system_prompt_bytes"] + ref["tool_schema_bytes"],
            "baseline_avg_prompt_bytes": round(ref_prompt_bytes, 1),
            "assumed_cache_hit_rate_pct": round(ref_hit * 100.0, 1),
            "prompt_overhead_ratio_vs_baseline": (
                round(soma_avg_prompt / ref_prompt_bytes, 3) if ref_prompt_bytes > 0 and soma_avg_prompt > 0 else None
            ),
            "effective_billed_tokens_soma": round(soma_eff, 2),
            "effective_billed_tokens_baseline": round(ref_eff, 2),
            "harnesstax_cost_multiplier": (
                round(soma_eff / ref_eff, 3) if ref_eff > 0 else None
            ),
            "notes": ref["notes"],
        }

    return comparisons


def _render_markdown_report(report: dict[str, Any]) -> str:
    tier = report["execution_tier"]
    if tier == "REAL_API_RUN":
        banner = "> **EXECUTION TIER: `REAL_API_RUN`** — backed by `real_provider_receipt` usage records."
    elif tier == "OFFLINE_PLAN_ONLY":
        banner = "> **EXECUTION TIER: `OFFLINE_PLAN_ONLY`** — zero-key dry-run prompt planning (`plan_only`). No LLM calls were made."
    else:
        banner = "> **EXECUTION TIER: `OFFLINE_MOCK_SMOKE`** — deterministic loopback mock server (`simulated_mock_server`). Not a real API benchmark."

    lines = [
        "# Axon Soma HarnessTax Benchmark Report",
        "",
        banner,
        "",
        "## Summary",
        "",
        "| Metric | Value |",
        "| --- | --- |",
        f"| Mode | `{report['mode']}` |",
        f"| Execution Tier | `{report['execution_tier']}` |",
        f"| Usage Provenance | `{report['usage_provenance']}` |",
        f"| Pass@1 | `{report['pass_at_1']:.3f}` ({report['passed_tasks']}/{report['total_tasks']}) |",
        f"| Avg First-Round Prompt Bytes | `{report['avg_first_round_prompt_bytes']}` |",
        f"| Avg First-Round Prefix Bytes | `{report['avg_first_round_prefix_bytes']}` |",
        f"| Total Input Tokens | `{report['total_input_tokens']}` |",
        f"| Total Cached Tokens | `{report['total_cached_tokens']}` |",
        f"| Total Output Tokens | `{report['total_output_tokens']}` |",
        f"| Cache Hit Rate (%) | `{report['cache_hit_rate_pct']}` |",
        f"| Total Wall-Clock (ms) | `{report['total_wall_clock_ms']}` |",
        "",
        "## HarnessTax Comparison (Soma vs Baselines)",
        "",
        "| Baseline | Source | Est. Avg Prompt Bytes | Prompt Ratio (Soma/Base) | Cost Multiplier (Soma/Base) |",
        "| --- | --- | --- | --- | --- |",
    ]
    for cmp_data in report["harnesstax_comparison"].values():
        lines.append(
            f"| {cmp_data['label']} | `{cmp_data['source']}` | "
            f"`{cmp_data['baseline_avg_prompt_bytes']}` | "
            f"`{cmp_data['prompt_overhead_ratio_vs_baseline']}` | "
            f"`{cmp_data['harnesstax_cost_multiplier']}` |"
        )

    lines.extend(
        [
            "",
            "## Per-Task Results",
            "",
            "| Task | Status | Exit | Passed | Rounds | First Prompt Bytes | Input | Cached | Cache Hit % | Tools | Provenance | Wall (ms) |",
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
        ]
    )
    for t in report["tasks"]:
        ht = t["harness_tax"]
        hit = f"{ht['cache_hit_rate_pct']:.1f}" if isinstance(ht.get("cache_hit_rate_pct"), (int, float)) else "-"
        tools = ", ".join(t.get("tools_used") or []) or "-"
        lines.append(
            f"| `{t['task_id']}` | `{t['status']}` | `{t['exit_code']}` | `{'PASS' if t['passed'] else 'FAIL'}` | "
            f"`{ht.get('total_rounds', 0)}` | `{ht.get('first_round_prompt_bytes')}` | "
            f"`{ht.get('input_tokens', 0)}` | `{ht.get('cached_tokens', 0)}` | `{hit}` | "
            f"{tools} | `{t['usage_provenance']}` | `{ht.get('wall_clock_ms', 0)}` |"
        )

    return "\n".join(lines) + "\n"


def run_comparison(
    *,
    tasks_dir: Path,
    output_dir: Path,
    mode: str,
    soma_bin: Path | None = None,
    model: str | None = None,
    baseline_metrics: Path | None = None,
) -> dict[str, Any]:
    resolved_bin = find_soma_binary(str(soma_bin) if soma_bin else None)
    tasks = _load_tasks(tasks_dir)
    output_dir = output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    effective_model = model or ("soma-mock-bench" if mode == "offline-mock" else None)

    suite_started = time.monotonic()
    task_results: list[dict[str, Any]] = []
    seen_provenances: set[str] = set()

    for task in tasks:
        task_id = str(task["id"])
        task_out = output_dir / "tasks" / task_id
        task_ws = task_out / "workspace"
        if task_ws.exists():
            shutil.rmtree(task_ws)
        shutil.copytree(task["_dir"] / "workspace", task_ws)

        perm_mode = "plan_only" if mode == "plan-only" else str(task.get("permission_mode") or "safe_auto")
        expected_exit = 0 if mode == "plan-only" else int(task.get("expected_exit_code", 0))
        verify_cmd = None if mode == "plan-only" else task.get("verify_cmd")
        max_rounds = int(task.get("max_rounds", 15))
        timeout_secs = int(task.get("timeout_secs", 60))

        if mode == "offline-mock":
            mock_script = task.get("mock_script") or []
            with _MockOpenAiServer(mock_script, effective_model or "soma-mock-bench") as srv:
                metrics = run_harbor_task(
                    task_id=task_id,
                    instruction=task["_instruction"],
                    workspace=task_ws,
                    artifacts_dir=task_out,
                    soma_bin=resolved_bin,
                    permission_mode=perm_mode,
                    model=effective_model,
                    max_rounds=max_rounds,
                    timeout_secs=timeout_secs,
                    verify_cmd=verify_cmd,
                    expected_exit_code=expected_exit,
                    extra_env={
                        "SOMA_PROVIDER_ID": "mock-offline",
                        "SOMA_ENDPOINT_URL": srv.endpoint_url,
                        "SOMA_MODEL": effective_model or "soma-mock-bench",
                    },
                    isolate_env=True,
                )
        elif mode == "plan-only":
            metrics = run_harbor_task(
                task_id=task_id,
                instruction=task["_instruction"],
                workspace=task_ws,
                artifacts_dir=task_out,
                soma_bin=resolved_bin,
                permission_mode="plan_only",
                model=effective_model,
                max_rounds=max_rounds,
                timeout_secs=timeout_secs,
                verify_cmd=None,
                expected_exit_code=0,
                extra_env=None,
                isolate_env=True,
            )
        else:
            metrics = run_harbor_task(
                task_id=task_id,
                instruction=task["_instruction"],
                workspace=task_ws,
                artifacts_dir=task_out,
                soma_bin=resolved_bin,
                permission_mode=perm_mode,
                model=effective_model,
                max_rounds=max_rounds,
                timeout_secs=timeout_secs,
                verify_cmd=verify_cmd,
                expected_exit_code=expected_exit,
                extra_env=None,
                isolate_env=False,
            )

        check_failures = _evaluate_task_checks(task, metrics, task_ws)
        if check_failures:
            metrics["passed"] = False
            metrics["check_failures"] = check_failures
        seen_provenances.add(str(metrics["usage_provenance"]))
        task_results.append(metrics)

    total_wall_clock_ms = int((time.monotonic() - suite_started) * 1000)
    total_tasks = len(task_results)
    passed_tasks = sum(1 for t in task_results if t["passed"])
    pass_at_1 = passed_tasks / total_tasks if total_tasks > 0 else 0.0

    prompt_byte_vals = [
        int(t["harness_tax"]["first_round_prompt_bytes"])
        for t in task_results
        if isinstance(t["harness_tax"].get("first_round_prompt_bytes"), int)
    ]
    prefix_byte_vals = [
        int(t["harness_tax"]["first_round_prefix_bytes"])
        for t in task_results
        if isinstance(t["harness_tax"].get("first_round_prefix_bytes"), int)
    ]
    total_input = sum(int(t["harness_tax"].get("input_tokens") or 0) for t in task_results)
    total_cached = sum(int(t["harness_tax"].get("cached_tokens") or 0) for t in task_results)
    total_output = sum(int(t["harness_tax"].get("output_tokens") or 0) for t in task_results)
    cache_hit_rate_pct = round(total_cached / total_input * 100.0, 2) if total_input > 0 else None

    if mode == "plan-only" or seen_provenances == {"plan_only"}:
        aggregate_provenance = "plan_only"
        execution_tier = "OFFLINE_PLAN_ONLY"
    elif "real_provider_receipt" in seen_provenances and seen_provenances == {"real_provider_receipt"} and mode == "real-api":
        aggregate_provenance = "real_provider_receipt"
        execution_tier = "REAL_API_RUN"
    elif "simulated_mock_server" in seen_provenances:
        aggregate_provenance = "simulated_mock_server"
        execution_tier = "OFFLINE_MOCK_SMOKE"
    else:
        aggregate_provenance = ",".join(sorted(seen_provenances)) or "none"
        execution_tier = "OFFLINE_MOCK_SMOKE"

    summary_core: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "mode": mode,
        "execution_tier": execution_tier,
        "usage_provenance": aggregate_provenance,
        "is_real_api_run": execution_tier == "REAL_API_RUN",
        "total_tasks": total_tasks,
        "passed_tasks": passed_tasks,
        "pass_at_1": round(pass_at_1, 4),
        "avg_first_round_prompt_bytes": (
            round(sum(prompt_byte_vals) / len(prompt_byte_vals), 1) if prompt_byte_vals else None
        ),
        "avg_first_round_prefix_bytes": (
            round(sum(prefix_byte_vals) / len(prefix_byte_vals), 1) if prefix_byte_vals else None
        ),
        "total_input_tokens": total_input,
        "total_cached_tokens": total_cached,
        "total_output_tokens": total_output,
        "cache_hit_rate_pct": cache_hit_rate_pct,
        "total_wall_clock_ms": total_wall_clock_ms,
        "soma_bin": str(resolved_bin),
        "model": effective_model,
    }
    summary_core["harnesstax_comparison"] = _build_baseline_comparison(summary_core, baseline_metrics)
    summary_core["tasks"] = task_results

    metrics_path = output_dir / "metrics.json"
    metrics_path.write_text(
        json.dumps(summary_core, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    report_path = output_dir / "report.md"
    report_path.write_text(_render_markdown_report(summary_core), encoding="utf-8")
    return summary_core


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Run a benchmark task suite with Axon Soma and generate HarnessTax comparison metrics."
    )
    parser.add_argument(
        "--tasks-dir",
        default=str(SCRIPT_DIR / "smoke_tasks"),
        help="Directory containing task subdirectories with task.json, instruction.md, and workspace/.",
    )
    parser.add_argument(
        "--output-dir",
        help="Output directory for metrics.json, report.md, and per-task artifacts (defaults to temp dir).",
    )
    parser.add_argument(
        "--mode",
        choices=("offline-mock", "plan-only", "real-api"),
        default="offline-mock",
        help="Execution mode (default: offline-mock).",
    )
    parser.add_argument("--soma-bin", help="Explicit path to `soma-core` executable.")
    parser.add_argument("--model", help="Optional model identifier override.")
    parser.add_argument("--baseline-metrics", help="Optional JSON file with measured baseline metrics.")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    output_dir = (
        Path(args.output_dir)
        if args.output_dir
        else Path(tempfile.mkdtemp(prefix="soma-harnesstax-"))
    )
    try:
        report = run_comparison(
            tasks_dir=Path(args.tasks_dir),
            output_dir=output_dir,
            mode=args.mode,
            soma_bin=Path(args.soma_bin) if args.soma_bin else None,
            model=args.model,
            baseline_metrics=Path(args.baseline_metrics) if args.baseline_metrics else None,
        )
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    compact = {
        "execution_tier": report["execution_tier"],
        "usage_provenance": report["usage_provenance"],
        "pass_at_1": report["pass_at_1"],
        "passed_tasks": report["passed_tasks"],
        "total_tasks": report["total_tasks"],
        "avg_first_round_prompt_bytes": report["avg_first_round_prompt_bytes"],
        "cache_hit_rate_pct": report["cache_hit_rate_pct"],
        "total_wall_clock_ms": report["total_wall_clock_ms"],
        "metrics_path": str(output_dir.resolve() / "metrics.json"),
        "report_path": str(output_dir.resolve() / "report.md"),
    }
    print(json.dumps(compact, indent=2, ensure_ascii=False))
    return 0 if report["passed_tasks"] == report["total_tasks"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
