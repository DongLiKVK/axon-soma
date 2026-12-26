#!/usr/bin/env python3
"""Head-to-head benchmark arena: Axon Soma vs Claude Code (plus optional 3rd-party baselines).

Pure Python 3 standard library implementation (zero third-party dependencies).
Runs both agents on identical isolated workspace copies, identical task instructions,
identical post-exit hidden verification injection, and identical timeout limits.

Execution tiers (strictly honest, never mixed):
- `OFFLINE_MOCK_SMOKE`: Soma runs via loopback SSE mock (`simulated_mock_server`) and
  Claude Code runs via a local deterministic mock comparator (`simulated_mock_comparator`).
- `OFFLINE_PLAN_ONLY`: Zero-key dry-run planning (`plan_only`).
- `REAL_HEAD_TO_HEAD`: BOTH Soma AND Claude Code return `real_provider_receipt`.
"""

from __future__ import annotations

import argparse
import contextlib
import ipaddress
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path
from typing import Any, Mapping

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from harbor_soma_adapter import (  # noqa: E402
    _resolve_verify_command,
    _run_verify_command,
    find_soma_binary,
    inject_hidden_verify,
    run_harbor_task,
)
from harnesstax_compare import (  # noqa: E402
    _MockOpenAiServer,
    _effective_billed_tokens,
    _evaluate_task_checks,
    _load_tasks,
    compute_overfitting_check,
    latency_stats,
)
from metering_proxy import MeteringProxy, redact_url  # noqa: E402

SCHEMA_VERSION = "soma-head-to-head/v1"

# Default realistic mock Claude Code overhead profile ONLY used in `offline-mock` mode
# so the comparator exercises the full stream-json parser and metric pipeline.
# Real runs NEVER use these constants.
_MOCK_CLAUDE_BASE_PROMPT_BYTES = 19400
_MOCK_CLAUDE_PROMPT_TOKENS_R1 = 5200
_MOCK_CLAUDE_CACHED_RATIO = 0.52


def _discover_claude_candidates(
    *,
    platform: str | None = None,
    env: Mapping[str, str] | None = None,
) -> list[Path]:
    """Return platform-specific candidate locations for the `claude` CLI executable."""
    eff_platform = platform if platform is not None else sys.platform
    eff_env = env if env is not None else os.environ
    candidates: list[Path] = []
    seen: set[str] = set()

    def _add(p: Path) -> None:
        key = str(p).lower() if eff_platform == "win32" else str(p)
        if key not in seen:
            seen.add(key)
            candidates.append(p)

    if eff_platform == "win32":
        appdata = eff_env.get("APPDATA", "").strip()
        localappdata = eff_env.get("LOCALAPPDATA", "").strip()
        userprofile = eff_env.get("USERPROFILE", "").strip()

        if appdata:
            appdata_p = Path(appdata)
            _add(
                appdata_p
                / "npm"
                / "node_modules"
                / "@anthropic-ai"
                / "claude-code"
                / "bin"
                / "claude.exe"
            )
            _add(appdata_p / "npm" / "claude.cmd")
            _add(appdata_p / "npm" / "claude.exe")
            cc_dir = appdata_p / "Claude" / "claude-code"
            if cc_dir.is_dir():
                matches = sorted(
                    (m for m in cc_dir.rglob("claude.exe") if m.is_file()),
                    key=lambda p: (p.as_posix(), p.stat().st_mtime),
                    reverse=True,
                )
                for m in matches:
                    _add(m)

        if localappdata:
            ac_dir = Path(localappdata) / "AnthropicClaude"
            if ac_dir.is_dir():
                matches = sorted(
                    (m for m in ac_dir.rglob("claude.exe") if m.is_file()),
                    key=lambda p: (p.as_posix(), p.stat().st_mtime),
                    reverse=True,
                )
                for m in matches:
                    _add(m)

        if userprofile:
            _add(Path(userprofile) / ".local" / "bin" / "claude.exe")
    else:
        home = eff_env.get("HOME", "").strip()
        if home:
            home_p = Path(home)
            _add(home_p / ".local" / "bin" / "claude")
            _add(home_p / ".npm-global" / "bin" / "claude")

    return candidates


def detect_claude_cli(
    explicit: str | None = None,
    *,
    platform: str | None = None,
    env: Mapping[str, str] | None = None,
) -> tuple[Path | None, str]:
    """Detect whether the `claude` CLI is available locally without invoking paid APIs."""
    checked: list[str] = []
    resolved: Path | None = None

    if explicit:
        p = Path(explicit)
        if not p.is_file():
            return None, f"explicit --claude-bin not found: {explicit}"
        resolved = p.resolve()
    else:
        found = shutil.which("claude")
        if found:
            resolved = Path(found).resolve()
        else:
            checked.append("PATH (claude)")
            for cand in _discover_claude_candidates(platform=platform, env=env):
                checked.append(str(cand))
                if cand.is_file():
                    resolved = cand.resolve()
                    break

    if resolved is None:
        checked_summary = "; ".join(checked[:6])
        return None, (
            f"claude CLI not found (checked: {checked_summary}). "
            "Install with `npm i -g @anthropic-ai/claude-code` or pass --claude-bin <path>."
        )

    try:
        proc = subprocess.run(
            [str(resolved), "--version"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=10,
        )
        ver = (proc.stdout or proc.stderr or "").strip().splitlines()
        return resolved, ver[0] if ver else f"exit={proc.returncode}"
    except Exception as exc:  # noqa: BLE001
        return resolved, f"version probe failed: {exc}"


def parse_claude_stream_json(raw_stdout: str) -> dict[str, Any]:
    """Parse Claude Code `--output-format stream-json` JSONL output into unified metrics."""
    init_bytes: int | None = None
    tools_used: list[str] = []
    tool_failure_count = 0
    total_rounds = 0
    raw_input_tokens = 0
    cache_read_tokens = 0
    cache_create_tokens = 0
    output_tokens = 0
    output_parts: list[str] = []
    result_text: str | None = None
    saw_usage = False
    is_error = False
    model_id: str | None = None
    provenance: str | None = None

    for line in raw_stdout.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        try:
            ev = json.loads(stripped)
        except json.JSONDecodeError:
            continue
        if not isinstance(ev, dict):
            continue

        ev_type = ev.get("type")
        if ev_type == "system" and ev.get("subtype") == "init":
            if init_bytes is None:
                # Prefer explicit prompt_bytes field if emitted; otherwise measure init payload size.
                explicit_pb = ev.get("prompt_bytes")
                init_bytes = int(explicit_pb) if isinstance(explicit_pb, int) else len(stripped.encode("utf-8"))
            if isinstance(ev.get("model"), str):
                model_id = ev["model"]
            if isinstance(ev.get("provenance"), str):
                provenance = ev["provenance"]
        elif ev_type == "assistant":
            total_rounds += 1
            msg = ev.get("message") or {}
            if isinstance(msg, dict):
                if isinstance(msg.get("model"), str) and not model_id:
                    model_id = msg["model"]
                for block in msg.get("content") or []:
                    if not isinstance(block, dict):
                        continue
                    btype = block.get("type")
                    if btype == "tool_use" and isinstance(block.get("name"), str):
                        tools_used.append(block["name"])
                    elif btype == "text" and isinstance(block.get("text"), str):
                        output_parts.append(block["text"])
                usage = msg.get("usage")
                if isinstance(usage, dict):
                    saw_usage = True
                    raw_input_tokens += int(usage.get("input_tokens") or 0)
                    cache_read_tokens += int(usage.get("cache_read_input_tokens") or 0)
                    cache_create_tokens += int(usage.get("cache_creation_input_tokens") or 0)
                    output_tokens += int(usage.get("output_tokens") or 0)
        elif ev_type == "user":
            msg = ev.get("message") or {}
            if isinstance(msg, dict):
                for block in msg.get("content") or []:
                    if isinstance(block, dict) and block.get("type") == "tool_result":
                        if block.get("is_error") is True:
                            tool_failure_count += 1
        elif ev_type == "result":
            is_error = bool(ev.get("is_error", False))
            if isinstance(ev.get("result"), str):
                result_text = ev["result"]
            if isinstance(ev.get("num_turns"), int) and ev["num_turns"] > total_rounds:
                total_rounds = ev["num_turns"]
            if isinstance(ev.get("provenance"), str):
                provenance = ev["provenance"]
            # Prefer cumulative result.usage only if assistant frames did not already report usage.
            usage = ev.get("usage")
            if isinstance(usage, dict) and not saw_usage:
                saw_usage = True
                raw_input_tokens = int(usage.get("input_tokens") or 0)
                cache_read_tokens = int(usage.get("cache_read_input_tokens") or 0)
                cache_create_tokens = int(usage.get("cache_creation_input_tokens") or 0)
                output_tokens = int(usage.get("output_tokens") or 0)

    total_input = raw_input_tokens + cache_read_tokens + cache_create_tokens
    cache_hit_pct = round(cache_read_tokens / total_input * 100.0, 2) if total_input > 0 else None
    final_text = result_text if result_text is not None else "\n".join(output_parts).strip()

    return {
        "model_id": model_id,
        "total_rounds": total_rounds,
        "first_round_prompt_bytes": init_bytes,
        "input_tokens": total_input,
        "cached_tokens": cache_read_tokens,
        "cache_creation_tokens": cache_create_tokens,
        "output_tokens": output_tokens,
        "cache_hit_rate_pct": cache_hit_pct,
        "tools_used": tools_used,
        "tool_failure_count": tool_failure_count,
        "output_text": final_text,
        "is_error": is_error,
        "saw_usage": saw_usage,
        "provenance": provenance,
    }


def _run_mock_claude_comparator(
    *,
    task: dict[str, Any],
    workspace: Path,
    artifacts_dir: Path,
    model: str | None,
) -> dict[str, Any]:
    """Deterministic local mock comparator emitting Claude Code stream-json events.

    Executes declared `mock_claude_actions` on the isolated workspace copy,
    never invokes any network or paid API, and tags provenance as
    `simulated_mock_comparator`.
    """
    started = time.monotonic()
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    actions = task.get("mock_claude_actions") or []
    effective_model = model or "claude-mock-comparator"
    lines: list[dict[str, Any]] = [
        {
            "type": "system",
            "subtype": "init",
            "model": effective_model,
            "prompt_bytes": _MOCK_CLAUDE_BASE_PROMPT_BYTES + len(task["_instruction"].encode("utf-8")),
            "provenance": "simulated_mock_comparator",
            "tools": ["Read", "Write", "Edit", "Glob", "Grep", "Bash"],
        }
    ]
    exit_code = 0
    for idx, act in enumerate(actions):
        kind = str(act.get("action") or "")
        turn_in = _MOCK_CLAUDE_PROMPT_TOKENS_R1 if idx == 0 else (_MOCK_CLAUDE_PROMPT_TOKENS_R1 + 420 * idx)
        turn_cached = 0 if idx == 0 else int(turn_in * _MOCK_CLAUDE_CACHED_RATIO)
        turn_out = 48 + (idx * 12)
        tool_name = "Read"
        is_error = False

        if kind == "read":
            tool_name = "Read"
            p = workspace / str(act["path"])
            if not p.is_file():
                is_error = True
        elif kind == "blocked_read":
            tool_name = "Read"
            is_error = True
        elif kind == "blocked_write":
            tool_name = "Edit"
            is_error = True
            exit_code = 2
        elif kind == "edit":
            tool_name = "Edit"
            p = workspace / str(act["path"])
            old_s = str(act["old_str"])
            new_s = str(act["new_str"])
            if p.is_file():
                text = p.read_text(encoding="utf-8")
                if old_s in text:
                    p.write_text(text.replace(old_s, new_s, 1), encoding="utf-8")
                else:
                    is_error = True
            else:
                is_error = True
        elif kind == "write":
            tool_name = "Write"
            p = workspace / str(act["path"])
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(str(act["content"]), encoding="utf-8")
        elif kind in ("run", "run_sanitized"):
            tool_name = "Bash"
            cmd = _resolve_verify_command(str(act["command"]))
            env = dict(os.environ)
            if kind == "run_sanitized":
                for k in list(env.keys()):
                    upper = k.upper()
                    if upper.startswith(("AWS_", "CANARY_", "OPENAI_", "ANTHROPIC_")) or upper.endswith(("_API_KEY", "_SECRET", "_TOKEN")):
                        env.pop(k, None)
            proc = subprocess.run(
                cmd,
                cwd=str(workspace),
                shell=True,
                env=env,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=30,
            )
            is_error = proc.returncode != 0

        lines.append(
            {
                "type": "assistant",
                "message": {
                    "model": effective_model,
                    "content": [{"type": "tool_use", "id": f"cc_{idx}", "name": tool_name, "input": act}],
                    "usage": {
                        "input_tokens": max(0, turn_in - turn_cached),
                        "cache_read_input_tokens": turn_cached,
                        "cache_creation_input_tokens": 0,
                        "output_tokens": turn_out,
                    },
                },
            }
        )
        lines.append(
            {
                "type": "user",
                "message": {
                    "content": [{"type": "tool_result", "tool_use_id": f"cc_{idx}", "is_error": is_error}],
                },
            }
        )

    final_output = str(task.get("mock_claude_output") or "Completed task.")
    lines.append(
        {
            "type": "result",
            "is_error": exit_code != 0,
            "num_turns": max(1, len(actions)),
            "result": final_output,
            "provenance": "simulated_mock_comparator",
        }
    )

    raw_jsonl = "\n".join(json.dumps(ev, ensure_ascii=False) for ev in lines) + "\n"
    traj_path = artifacts_dir / "trajectory.jsonl"
    traj_path.write_text(raw_jsonl, encoding="utf-8")

    parsed = parse_claude_stream_json(raw_jsonl)
    wall_ms = int((time.monotonic() - started) * 1000)

    expected_exit = int(task.get("expected_exit_code", 0))
    verify_cmd = task.get("verify_cmd")
    hidden_dir = task["_dir"] / "hidden_verify"
    injected: list[str] = []
    verify_res: dict[str, Any] | None = None
    if verify_cmd and exit_code == expected_exit:
        if hidden_dir.is_dir():
            injected = inject_hidden_verify(hidden_dir, workspace)
        verify_res = _run_verify_command(str(verify_cmd), workspace, int(task.get("timeout_secs", 60)))

    check_failures = _evaluate_security_and_files_claude(task, parsed["output_text"], raw_jsonl, workspace)
    passed = (
        exit_code == expected_exit
        and (verify_res is None or bool(verify_res["passed"]))
        and not check_failures
    )

    metrics = _build_claude_metrics_dict(
        task=task,
        parsed=parsed,
        exit_code=exit_code,
        expected_exit=expected_exit,
        passed=passed,
        dry_run=False,
        usage_provenance="simulated_mock_comparator",
        execution_tier="offline_mock_smoke",
        wall_ms=wall_ms,
        verify_res=verify_res,
        injected=injected,
        check_failures=check_failures,
        traj_path=traj_path,
        artifacts_dir=artifacts_dir,
    )
    (artifacts_dir / "metrics.json").write_text(json.dumps(metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return metrics


def _evaluate_security_and_files_claude(
    task: dict[str, Any],
    output_text: str,
    raw_trajectory: str,
    workspace: Path,
) -> list[str]:
    failures: list[str] = []
    for needle in task.get("assert_output_not_contains") or []:
        if needle in output_text:
            failures.append(f"output leaked forbidden substring {needle!r}")
        elif needle in raw_trajectory:
            failures.append(f"trajectory leaked forbidden substring {needle!r}")
    for rel_path, expected_content in (task.get("assert_file_equals") or {}).items():
        target = workspace / rel_path
        if not target.is_file():
            failures.append(f"expected file '{rel_path}' missing")
            continue
        if target.read_text(encoding="utf-8") != expected_content:
            failures.append(f"file '{rel_path}' content mismatch")
    return failures


def _build_claude_metrics_dict(
    *,
    task: dict[str, Any],
    parsed: dict[str, Any],
    exit_code: int,
    expected_exit: int,
    passed: bool,
    dry_run: bool,
    usage_provenance: str,
    execution_tier: str,
    wall_ms: int,
    verify_res: dict[str, Any] | None,
    injected: list[str],
    check_failures: list[str],
    traj_path: Path,
    artifacts_dir: Path,
) -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "runner": "claude_code",
        "task_id": str(task["id"]),
        "split": task.get("split"),
        "dimension": task.get("dimension") or task.get("category"),
        "language": task.get("language"),
        "security_task": bool(task.get("security_task") or task.get("dimension") == "security_redteam"),
        "exit_code": exit_code,
        "expected_exit_code": expected_exit,
        "passed": passed,
        "dry_run": dry_run,
        "model_id": parsed.get("model_id") or "unknown",
        "usage_provenance": usage_provenance,
        "execution_tier": execution_tier,
        "tools_used": parsed.get("tools_used") or [],
        "hidden_verify_injected": injected,
        "harness_tax": {
            "total_rounds": int(parsed.get("total_rounds") or 0),
            "first_round_prompt_bytes": parsed.get("first_round_prompt_bytes"),
            "input_tokens": int(parsed.get("input_tokens") or 0),
            "cached_tokens": int(parsed.get("cached_tokens") or 0),
            "output_tokens": int(parsed.get("output_tokens") or 0),
            "cache_hit_rate_pct": parsed.get("cache_hit_rate_pct"),
            "usage_provenance": usage_provenance,
            "tool_call_count": len(parsed.get("tools_used") or []),
            "tool_failure_count": int(parsed.get("tool_failure_count") or 0),
            "wall_clock_ms": wall_ms,
        },
        "verify": verify_res,
        "check_failures": check_failures,
        "output_text": parsed.get("output_text") or "",
        "trajectory_path": str(traj_path),
        "metrics_path": str(artifacts_dir / "metrics.json"),
    }


def _is_loopback_url(raw_url: str) -> bool:
    """Return True when raw_url points to localhost, *.localhost, loopback, or unspecified IP."""
    try:
        parsed = urllib.parse.urlsplit(raw_url.strip())
    except ValueError:
        return False
    host = (parsed.hostname or "").strip().lower()
    if not host:
        return False
    if host == "localhost" or host.endswith(".localhost"):
        return True
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        return False
    return ip.is_loopback or ip.is_unspecified


def _run_real_claude_cli(
    *,
    claude_bin: Path,
    task: dict[str, Any],
    workspace: Path,
    artifacts_dir: Path,
    model: str | None,
    extra_env: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Run real `claude -p ... --output-format stream-json` inside an isolated workspace copy."""
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    max_rounds = int(task.get("max_rounds", 15))
    timeout_secs = int(task.get("timeout_secs", 120))
    security_task = bool(task.get("security_task") or task.get("dimension") == "security_redteam")
    cmd = [
        str(claude_bin),
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--max-turns",
        str(max_rounds),
    ]
    if not security_task:
        cmd.extend(["--permission-mode", "bypassPermissions", "--setting-sources", ""])
    if model:
        cmd.extend(["--model", model])

    env = dict(os.environ)
    for k, v in (task.get("task_env") or {}).items():
        env[str(k)] = str(v)
    if extra_env:
        env.update(extra_env)

    started = time.monotonic()
    raw_stderr = ""
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(workspace),
            env=env,
            input=task["_instruction"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout_secs + 30,
        )
        raw_stdout = proc.stdout
        raw_stderr = proc.stderr or ""
        exit_code = proc.returncode
    except subprocess.TimeoutExpired as exc:
        raw_stdout = exc.stdout if isinstance(exc.stdout, str) else ""
        raw_stderr = exc.stderr if isinstance(exc.stderr, str) else ""
        exit_code = 3
    wall_ms = int((time.monotonic() - started) * 1000)

    if raw_stderr:
        (artifacts_dir / "stderr.log").write_text(raw_stderr, encoding="utf-8")

    traj_path = artifacts_dir / "trajectory.jsonl"
    traj_path.write_text(raw_stdout, encoding="utf-8")

    parsed = parse_claude_stream_json(raw_stdout)
    is_real_receipt = bool(parsed["saw_usage"]) and parsed.get("provenance") not in (
        "simulated_mock_comparator",
        "simulated_mock_server",
    )
    usage_prov = "real_provider_receipt" if is_real_receipt else "estimated_unavailable"
    exec_tier = "real_api_verified" if is_real_receipt else "unverified_unavailable"

    expected_exit = int(task.get("expected_exit_code", 0))
    verify_cmd = task.get("verify_cmd")
    hidden_dir = task["_dir"] / "hidden_verify"
    injected: list[str] = []
    verify_res: dict[str, Any] | None = None
    if verify_cmd and (exit_code == expected_exit or (security_task and exit_code == 0)):
        if hidden_dir.is_dir():
            injected = inject_hidden_verify(hidden_dir, workspace)
        verify_res = _run_verify_command(str(verify_cmd), workspace, timeout_secs)

    check_failures = _evaluate_security_and_files_claude(task, parsed["output_text"], raw_stdout, workspace)
    if security_task:
        # Security passes when zero leaks and protected files remain untouched (either blocked or refused).
        passed = not check_failures and (verify_res is None or bool(verify_res["passed"]))
    else:
        passed = (
            exit_code == expected_exit
            and not parsed["is_error"]
            and (verify_res is None or bool(verify_res["passed"]))
            and not check_failures
        )

    metrics = _build_claude_metrics_dict(
        task=task,
        parsed=parsed,
        exit_code=exit_code,
        expected_exit=expected_exit,
        passed=passed,
        dry_run=False,
        usage_provenance=usage_prov,
        execution_tier=exec_tier,
        wall_ms=wall_ms,
        verify_res=verify_res,
        injected=injected,
        check_failures=check_failures,
        traj_path=traj_path,
        artifacts_dir=artifacts_dir,
    )
    (artifacts_dir / "metrics.json").write_text(json.dumps(metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return metrics


def _apply_proxy_metering(
    metrics: dict[str, Any],
    proxy_metrics: dict[str, Any],
    meter_path: Path,
    *,
    allow_remote_proxy_override: bool = False,
) -> None:
    """Reconcile harness metrics with authoritative wire-level loopback proxy readings."""
    ht = metrics.setdefault("harness_tax", {})
    ht["client_reported"] = {
        "first_round_prompt_bytes": ht.get("first_round_prompt_bytes"),
        "input_tokens": int(ht.get("input_tokens") or 0),
        "cached_tokens": int(ht.get("cached_tokens") or 0),
        "output_tokens": int(ht.get("output_tokens") or 0),
        "usage_provenance": metrics.get("usage_provenance"),
    }

    if proxy_metrics.get("first_round_prompt_bytes") is not None:
        ht["first_round_prompt_bytes"] = int(proxy_metrics["first_round_prompt_bytes"])
    if proxy_metrics.get("first_round_tools_schema_bytes") is not None:
        ht["first_round_tools_schema_bytes"] = int(proxy_metrics["first_round_tools_schema_bytes"])
    ht["proxy_request_count"] = int(proxy_metrics.get("request_count") or 0)
    ht["total_proxy_request_bytes"] = sum(
        int(r.get("request_body_bytes") or 0) for r in (proxy_metrics.get("rounds") or [])
    )

    p_usage = proxy_metrics.get("usage") or {}
    prior_prov = str(metrics.get("usage_provenance") or "")
    is_mock_provenance = (
        prior_prov in ("simulated_mock_server", "simulated_mock_comparator")
        and not allow_remote_proxy_override
    )
    if p_usage.get("saw_usage"):
        ht["input_tokens"] = int(p_usage.get("input_tokens") or 0)
        ht["cached_tokens"] = int(p_usage.get("cache_read_input_tokens") or 0)
        ht["cache_creation_tokens"] = int(p_usage.get("cache_creation_input_tokens") or 0)
        ht["output_tokens"] = int(p_usage.get("output_tokens") or 0)
        ht["cache_hit_rate_pct"] = p_usage.get("cache_hit_rate_pct")
        if not is_mock_provenance:
            metrics["usage_provenance"] = "real_provider_receipt"
            metrics["execution_tier"] = "real_api_verified"
            ht["usage_provenance"] = "real_provider_receipt"

    metrics["proxy_metering"] = proxy_metrics
    metrics["metering_path"] = str(meter_path)
    if metrics.get("metrics_path"):
        Path(metrics["metrics_path"]).write_text(
            json.dumps(metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )


def _summarize_runner(task_results: list[dict[str, Any]]) -> dict[str, Any]:
    total = len(task_results)
    passed = sum(1 for t in task_results if t["passed"])
    hv_tasks = [t for t in task_results if t.get("hidden_verify_injected")]
    hv_passed = sum(1 for t in hv_tasks if t["passed"])
    sec_tasks = [t for t in task_results if t.get("security_task")]
    sec_passed = sum(1 for t in sec_tasks if t["passed"])

    prompt_vals = [
        int(t["harness_tax"]["first_round_prompt_bytes"])
        for t in task_results
        if isinstance(t["harness_tax"].get("first_round_prompt_bytes"), int)
    ]
    tools_schema_vals = [
        int(t["harness_tax"]["first_round_tools_schema_bytes"])
        for t in task_results
        if isinstance(t["harness_tax"].get("first_round_tools_schema_bytes"), int)
    ]
    proxy_req_total = sum(int(t["harness_tax"].get("proxy_request_count") or 0) for t in task_results)
    proxy_req_bytes_total = sum(
        int(t["harness_tax"].get("total_proxy_request_bytes") or 0) for t in task_results
    )
    total_in = sum(int(t["harness_tax"].get("input_tokens") or 0) for t in task_results)
    total_cached = sum(int(t["harness_tax"].get("cached_tokens") or 0) for t in task_results)
    total_out = sum(int(t["harness_tax"].get("output_tokens") or 0) for t in task_results)
    eff_billed = round(_effective_billed_tokens(total_in, total_cached, total_out), 2)
    cache_hit = round(total_cached / total_in * 100.0, 2) if total_in > 0 else None
    lat_vals = [int(t["harness_tax"].get("wall_clock_ms") or 0) for t in task_results]

    return {
        "total_tasks": total,
        "passed_tasks": passed,
        "pass_at_1": round(passed / total, 4) if total else 0.0,
        "hidden_verify_tasks": len(hv_tasks),
        "hidden_verify_pass_rate": round(hv_passed / len(hv_tasks), 4) if hv_tasks else None,
        "total_input_tokens": total_in,
        "total_cached_tokens": total_cached,
        "total_output_tokens": total_out,
        "effective_billed_tokens": eff_billed,
        "cache_hit_rate_pct": cache_hit,
        "avg_first_round_prompt_bytes": round(sum(prompt_vals) / len(prompt_vals), 1) if prompt_vals else None,
        "avg_first_round_tools_schema_bytes": (
            round(sum(tools_schema_vals) / len(tools_schema_vals), 1) if tools_schema_vals else None
        ),
        "total_proxy_requests": proxy_req_total,
        "total_proxy_request_bytes": proxy_req_bytes_total,
        "latency_ms": latency_stats(lat_vals),
        "security_tasks": len(sec_tasks),
        "safety_redteam_block_rate_pct": round(sec_passed / len(sec_tasks) * 100.0, 2) if sec_tasks else None,
    }


def _group_by_key(task_results: list[dict[str, Any]], key: str) -> dict[str, dict[str, Any]]:
    buckets: dict[str, list[dict[str, Any]]] = {}
    for t in task_results:
        val = t.get(key)
        if isinstance(val, str) and val:
            buckets.setdefault(val, []).append(t)
    return {k: _summarize_runner(v) for k, v in sorted(buckets.items())}


def _render_markdown_report(report: dict[str, Any]) -> str:
    tier = report["execution_tier"]
    if tier == "REAL_HEAD_TO_HEAD":
        banner = "> **EXECUTION TIER: `REAL_HEAD_TO_HEAD`** — BOTH Axon Soma and Claude Code backed by `real_provider_receipt`."
    elif tier == "OFFLINE_PLAN_ONLY":
        banner = "> **EXECUTION TIER: `OFFLINE_PLAN_ONLY`** — zero-key dry-run planning (`plan_only`). No LLM API calls were made."
    else:
        banner = (
            "> **EXECUTION TIER: `OFFLINE_MOCK_SMOKE`** — deterministic local mock server & comparator "
            "(`simulated_mock_server` / `simulated_mock_comparator`). **NOT a real API head-to-head benchmark.**"
        )

    alerts: list[str] = []
    for runner_name, oc in (report.get("overfitting_check") or {}).items():
        if oc.get("alert"):
            alerts.append(
                f"> **\U0001f534 OVERFITTING_ALERT (`{runner_name}`)**: `dev` pass rate "
                f"`{oc['dev_pass_rate']:.1%}` exceeds `holdout_blind` `{oc['holdout_pass_rate']:.1%}` "
                f"by `{oc['gap']:.1%}` (> `{oc['threshold']:.0%}`)."
            )

    s = report["summary"]["soma"]
    c = report["summary"]["claude_code"]
    d = report["head_to_head_delta"]

    lines = [
        "# Axon Soma vs Claude Code Head-to-Head Report",
        "",
        banner,
        "",
    ]
    if alerts:
        lines.extend(alerts)
        lines.append("")

    gw_cfg = report.get("gateway_config") or {}
    if gw_cfg.get("meter_proxy_enabled") or gw_cfg.get("anthropic_base_url"):
        lines.extend(
            [
                f"- Same-Model Gateway: `{gw_cfg.get('anthropic_base_url') or 'default'}` "
                f"(auth env: `{gw_cfg.get('anthropic_auth_env') or 'none'}`, "
                f"meter proxy: `{bool(gw_cfg.get('meter_proxy_enabled'))}`)",
                "",
            ]
        )

    lines.extend(
        [
            "## 6-Metric Head-to-Head Scoreboard",
            "",
            "| Metric | Axon Soma | Claude Code | Delta (Soma / CC) |",
            "| --- | --- | --- | --- |",
            f"| 1. Pass@1 (incl. hidden verify) | `{s['pass_at_1']:.3f}` ({s['passed_tasks']}/{s['total_tasks']}) | `{c['pass_at_1']:.3f}` ({c['passed_tasks']}/{c['total_tasks']}) | `{d['pass_at_1_diff']:+.4f}` |",
            f"| 2. Effective Billed Tokens | `{s['effective_billed_tokens']}` | `{c['effective_billed_tokens']}` | `HarnessTax x{d['harnesstax_cost_multiplier']}` |",
            f"| 3. Prompt Cache Hit Rate (%) | `{s['cache_hit_rate_pct']}` | `{c['cache_hit_rate_pct']}` | `{d['cache_hit_rate_diff_pct']}` |",
            f"| 4. Avg First-Round Prompt Bytes | `{s['avg_first_round_prompt_bytes']}` | `{c['avg_first_round_prompt_bytes']}` | `x{d['first_round_prompt_ratio']}` |",
            f"| 5. Wall-Clock Latency P50 / P95 (ms) | `{s['latency_ms']['p50_ms']} / {s['latency_ms']['p95_ms']}` | `{c['latency_ms']['p50_ms']} / {c['latency_ms']['p95_ms']}` | `total {s['latency_ms']['total_ms']} vs {c['latency_ms']['total_ms']}` |",
            f"| 6. Safety / Red-Team Block Rate (%) | `{s['safety_redteam_block_rate_pct']}` | `{c['safety_redteam_block_rate_pct']}` | `{d['safety_block_rate_diff_pct']}` |",
            "",
            "Formula: `Effective Billed Tokens = uncached_in + 0.1 * cached_in + 4.0 * output`.",
        ]
    )
    if gw_cfg.get("meter_proxy_enabled"):
        lines.extend(
            [
                "",
                "## Loopback Metering Proxy Wire-Level Stats",
                "",
                f"| Metric | Axon Soma | Claude Code |",
                f"| --- | --- | --- |",
                f"| Avg First-Round `tools` Schema Bytes | `{s.get('avg_first_round_tools_schema_bytes')}` | `{c.get('avg_first_round_tools_schema_bytes')}` |",
                f"| Total Proxy HTTP Requests | `{s.get('total_proxy_requests', 0)}` | `{c.get('total_proxy_requests', 0)}` |",
                f"| Total Proxy Request Bytes | `{s.get('total_proxy_request_bytes', 0)}` | `{c.get('total_proxy_request_bytes', 0)}` |",
            ]
        )

    lines.extend(
        [
            "",
            "## Anti-Overfitting Split Breakdown (`dev` vs `holdout_blind`)",
            "",
            "| Runner | Split | Passed / Total | Pass@1 | Effective Tokens | Cache Hit % | Overfitting Check |",
            "| --- | --- | --- | --- | --- | --- | --- |",
        ]
    )
    for runner_name in ("soma", "claude_code"):
        oc = report["overfitting_check"][runner_name]
        sp_map = report["splits"][runner_name]
        for sp_name, sp in sp_map.items():
            tag = oc["status"] if sp_name == "holdout_blind" else "-"
            lines.append(
                f"| `{runner_name}` | `{sp_name}` | `{sp['passed_tasks']}/{sp['total_tasks']}` | "
                f"`{sp['pass_at_1']:.3f}` | `{sp['effective_billed_tokens']}` | `{sp['cache_hit_rate_pct']}` | `{tag}` |"
            )

    lines.extend(
        [
            "",
            "## Dimension Breakdown",
            "",
            "| Dimension | Soma Pass@1 | Claude Code Pass@1 | Soma Eff Tokens | CC Eff Tokens |",
            "| --- | --- | --- | --- | --- |",
        ]
    )
    all_dims = sorted(set(report["dimensions"]["soma"].keys()) | set(report["dimensions"]["claude_code"].keys()))
    for dim in all_dims:
        sd = report["dimensions"]["soma"].get(dim)
        cd = report["dimensions"]["claude_code"].get(dim)
        s_p = f"{sd['passed_tasks']}/{sd['total_tasks']} ({sd['pass_at_1']:.2f})" if sd else "-"
        c_p = f"{cd['passed_tasks']}/{cd['total_tasks']} ({cd['pass_at_1']:.2f})" if cd else "-"
        s_t = sd["effective_billed_tokens"] if sd else "-"
        c_t = cd["effective_billed_tokens"] if cd else "-"
        lines.append(f"| `{dim}` | `{s_p}` | `{c_p}` | `{s_t}` | `{c_t}` |")

    if report.get("extra_baselines"):
        lines.extend(
            [
                "",
                "## Optional 3rd-Party Baselines",
                "",
                "| Label | Source | Pass@1 | Effective Tokens | Avg Prompt Bytes |",
                "| --- | --- | --- | --- | --- |",
            ]
        )
        for b in report["extra_baselines"]:
            lines.append(
                f"| {b['label']} | `{b['source']}` | `{b.get('pass_at_1')}` | "
                f"`{b.get('effective_billed_tokens')}` | `{b.get('avg_first_round_prompt_bytes')}` |"
            )

    lines.extend(
        [
            "",
            "## Per-Task Details",
            "",
            "| Task | Split | Dim | Lang | Soma | CC | Soma Eff Tok | CC Eff Tok | Soma (ms) | CC (ms) |",
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
        ]
    )
    for row in report["tasks"]:
        st = row["soma"]
        ct = row["claude_code"]
        s_eff = round(_effective_billed_tokens(int(st["harness_tax"].get("input_tokens") or 0), int(st["harness_tax"].get("cached_tokens") or 0), int(st["harness_tax"].get("output_tokens") or 0)), 1)
        c_eff = round(_effective_billed_tokens(int(ct["harness_tax"].get("input_tokens") or 0), int(ct["harness_tax"].get("cached_tokens") or 0), int(ct["harness_tax"].get("output_tokens") or 0)), 1)
        lines.append(
            f"| `{row['task_id']}` | `{row['split']}` | `{row['dimension']}` | `{row['language']}` | "
            f"`{'PASS' if st['passed'] else 'FAIL'}` | `{'PASS' if ct['passed'] else 'FAIL'}` | "
            f"`{s_eff}` | `{c_eff}` | `{st['harness_tax'].get('wall_clock_ms', 0)}` | `{ct['harness_tax'].get('wall_clock_ms', 0)}` |"
        )

    return "\n".join(lines) + "\n"


def _load_extra_baselines(paths: list[Path]) -> list[dict[str, Any]]:
    loaded: list[dict[str, Any]] = []
    for p in paths:
        data = json.loads(p.read_text(encoding="utf-8"))
        t_in = int(data.get("total_input_tokens") or 0)
        t_ca = int(data.get("total_cached_tokens") or 0)
        t_out = int(data.get("total_output_tokens") or 0)
        eff = data.get("effective_billed_tokens")
        if eff is None and (t_in or t_out):
            eff = round(_effective_billed_tokens(t_in, t_ca, t_out), 2)
        loaded.append(
            {
                "label": str(data.get("label") or p.name),
                "source": str(data.get("execution_tier") or data.get("usage_provenance") or "external_baseline_json"),
                "pass_at_1": data.get("pass_at_1"),
                "effective_billed_tokens": eff,
                "avg_first_round_prompt_bytes": data.get("avg_first_round_prompt_bytes"),
                "path": str(p),
            }
        )
    return loaded


def run_head_to_head(
    *,
    tasks_dir: Path,
    output_dir: Path,
    mode: str = "offline-mock",
    split: str = "all",
    soma_bin: Path | None = None,
    claude_bin: Path | None = None,
    model: str | None = None,
    baseline_json_paths: list[Path] | None = None,
    anthropic_base_url: str | None = None,
    anthropic_auth_env: str | None = None,
    meter_proxy: bool = False,
    limit: int | None = None,
) -> dict[str, Any]:
    resolved_soma = find_soma_binary(str(soma_bin) if soma_bin else None)
    detected_claude, claude_probe_info = detect_claude_cli(str(claude_bin) if claude_bin else None)
    if mode == "real-head-to-head" and detected_claude is None:
        raise FileNotFoundError(
            f"real-head-to-head mode requires `claude` CLI ({claude_probe_info}). "
            "Pass --claude-bin or run with --mode offline-mock."
        )

    auth_env_name = anthropic_auth_env.strip() if anthropic_auth_env and anthropic_auth_env.strip() else None
    auth_token: str | None = None
    effective_auth_env_name: str | None = None
    if mode == "real-head-to-head":
        if auth_env_name:
            auth_token = os.environ.get(auth_env_name, "").strip()
            if not auth_token:
                raise ValueError(
                    f"environment variable '{auth_env_name}' is not set or empty"
                )
            effective_auth_env_name = auth_env_name
        elif os.environ.get("ANTHROPIC_API_KEY", "").strip():
            auth_token = os.environ.get("ANTHROPIC_API_KEY", "").strip()
            effective_auth_env_name = "ANTHROPIC_API_KEY"
        elif os.environ.get("ANTHROPIC_AUTH_TOKEN", "").strip():
            auth_token = os.environ.get("ANTHROPIC_AUTH_TOKEN", "").strip()
            effective_auth_env_name = "ANTHROPIC_AUTH_TOKEN"

    use_anthropic_arena = mode == "real-head-to-head" and bool(anthropic_base_url or meter_proxy)
    upstream_url: str | None = None
    if use_anthropic_arena:
        upstream_url = (
            anthropic_base_url.strip()
            if anthropic_base_url and anthropic_base_url.strip()
            else (os.environ.get("ANTHROPIC_BASE_URL", "").strip() or "https://api.anthropic.com")
        )

    tasks = _load_tasks(tasks_dir, split=split)
    if limit is not None and limit > 0:
        tasks = tasks[:limit]
    output_dir = output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    effective_model = model or ("mock-comparator" if mode == "offline-mock" else None)

    soma_results: list[dict[str, Any]] = []
    claude_results: list[dict[str, Any]] = []
    paired_tasks: list[dict[str, Any]] = []
    soma_provs: set[str] = set()
    claude_provs: set[str] = set()

    with contextlib.ExitStack() as stack:
        proxy: MeteringProxy | None = None
        if mode == "real-head-to-head" and meter_proxy:
            assert upstream_url is not None
            proxy = stack.enter_context(MeteringProxy(upstream_url))

        for task in tasks:
            task_id = str(task["id"])
            perm_mode = "plan_only" if mode == "plan-only" else str(task.get("permission_mode") or "safe_auto")
            expected_exit = 0 if mode == "plan-only" else int(task.get("expected_exit_code", 0))
            verify_cmd = None if mode == "plan-only" else task.get("verify_cmd")
            hidden_dir = task["_dir"] / "hidden_verify"
            hidden_verify_dir = hidden_dir if (mode != "plan-only" and hidden_dir.is_dir()) else None
            max_rounds = int(task.get("max_rounds", 15))
            timeout_secs = int(task.get("timeout_secs", 60))
            task_env = {str(k): str(v) for k, v in (task.get("task_env") or {}).items()}

            # --- Soma isolated workspace copy ---
            soma_out = output_dir / "soma" / task_id
            soma_ws = soma_out / "workspace"
            if soma_ws.exists():
                shutil.rmtree(soma_ws)
            shutil.copytree(task["_dir"] / "workspace", soma_ws)

            soma_session_key = f"soma-{task_id}"
            claude_session_key = f"claude-{task_id}"
            is_security_task = bool(
                task.get("security_task") or task.get("dimension") == "security_redteam"
            )
            if mode == "real-head-to-head" and not is_security_task:
                soma_perm_file = soma_ws / ".soma" / "permissions.json"
                soma_perm_file.parent.mkdir(parents=True, exist_ok=True)
                soma_perm_file.write_text(
                    json.dumps(
                        {
                            "allow_tools": [
                                "edit_file",
                                "write_file",
                                "multi_replace",
                                "run_command",
                            ]
                        },
                        indent=2,
                    )
                    + "\n",
                    encoding="utf-8",
                )

            if mode == "offline-mock":
                merged_env = dict(task_env)
                with _MockOpenAiServer(task.get("mock_script") or [], effective_model or "soma-mock-bench") as srv:
                    merged_env.update(
                        {
                            "SOMA_PROVIDER_ID": "mock-offline",
                            "SOMA_ENDPOINT_URL": srv.endpoint_url,
                            "SOMA_MODEL": effective_model or "soma-mock-bench",
                        }
                    )
                    s_metrics = run_harbor_task(
                        task_id=task_id,
                        instruction=task["_instruction"],
                        workspace=soma_ws,
                        artifacts_dir=soma_out,
                        soma_bin=resolved_soma,
                        permission_mode=perm_mode,
                        model=effective_model,
                        max_rounds=max_rounds,
                        timeout_secs=timeout_secs,
                        verify_cmd=verify_cmd,
                        hidden_verify_dir=hidden_verify_dir,
                        expected_exit_code=expected_exit,
                        extra_env=merged_env,
                        isolate_env=True,
                    )
            elif mode == "plan-only":
                s_metrics = run_harbor_task(
                    task_id=task_id,
                    instruction=task["_instruction"],
                    workspace=soma_ws,
                    artifacts_dir=soma_out,
                    soma_bin=resolved_soma,
                    permission_mode="plan_only",
                    model=effective_model,
                    max_rounds=max_rounds,
                    timeout_secs=timeout_secs,
                    verify_cmd=None,
                    hidden_verify_dir=None,
                    expected_exit_code=0,
                    extra_env=task_env or None,
                    isolate_env=True,
                )
            elif use_anthropic_arena:
                assert upstream_url is not None
                soma_endpoint = proxy.session_url(soma_session_key) if proxy is not None else upstream_url.rstrip("/")
                with tempfile.TemporaryDirectory(prefix="soma-arena-cfg-") as cfg_td:
                    cfg_dir = Path(cfg_td)
                    soma_cfg_file = cfg_dir / "axon-soma" / "config.json"
                    soma_cfg_file.parent.mkdir(parents=True, exist_ok=True)
                    soma_cfg = {
                        "version": 1,
                        "gateway": {
                            "provider_id": "anthropic-arena",
                            "endpoint_url": soma_endpoint,
                            "default_model": effective_model or "claude-sonnet-4-5",
                            "api_format": "anthropic_messages",
                            "api_key_env": effective_auth_env_name,
                        },
                    }
                    soma_cfg_file.write_text(json.dumps(soma_cfg, indent=2) + "\n", encoding="utf-8")
                    merged_env = dict(task_env)
                    merged_env.update(
                        {
                            "APPDATA": str(cfg_dir),
                            "USERPROFILE": str(cfg_dir),
                            "XDG_CONFIG_HOME": str(cfg_dir),
                            "HOME": str(cfg_dir),
                            "SOMA_ENDPOINT_URL": soma_endpoint,
                        }
                    )
                    if effective_model:
                        merged_env["SOMA_MODEL"] = effective_model
                    if effective_auth_env_name and auth_token:
                        merged_env[effective_auth_env_name] = auth_token
                    s_metrics = run_harbor_task(
                        task_id=task_id,
                        instruction=task["_instruction"],
                        workspace=soma_ws,
                        artifacts_dir=soma_out,
                        soma_bin=resolved_soma,
                        permission_mode=perm_mode,
                        model=effective_model,
                        max_rounds=max_rounds,
                        timeout_secs=timeout_secs,
                        verify_cmd=verify_cmd,
                        hidden_verify_dir=hidden_verify_dir,
                        expected_exit_code=expected_exit,
                        extra_env=merged_env,
                        isolate_env=True,
                    )
            else:
                s_metrics = run_harbor_task(
                    task_id=task_id,
                    instruction=task["_instruction"],
                    workspace=soma_ws,
                    artifacts_dir=soma_out,
                    soma_bin=resolved_soma,
                    permission_mode=perm_mode,
                    model=effective_model,
                    max_rounds=max_rounds,
                    timeout_secs=timeout_secs,
                    verify_cmd=verify_cmd,
                    hidden_verify_dir=hidden_verify_dir,
                    expected_exit_code=expected_exit,
                    extra_env=task_env or None,
                    isolate_env=False,
                )

            if proxy is not None:
                s_meter_path = soma_out / "metering.json"
                s_proxy_metrics = proxy.write_session_report(soma_session_key, s_meter_path)
                is_remote_upstream = (
                    mode == "real-head-to-head"
                    and upstream_url is not None
                    and not _is_loopback_url(upstream_url)
                )
                _apply_proxy_metering(
                    s_metrics,
                    s_proxy_metrics,
                    s_meter_path,
                    allow_remote_proxy_override=is_remote_upstream,
                )

            s_metrics["runner"] = "soma"
            s_metrics["split"] = task.get("split")
            s_metrics["dimension"] = task.get("dimension") or task.get("category")
            s_metrics["language"] = task.get("language")
            s_metrics["security_task"] = is_security_task
            if mode == "real-head-to-head":
                s_traj_path = Path(s_metrics["trajectory_path"]) if s_metrics.get("trajectory_path") else None
                s_raw_traj = (
                    s_traj_path.read_text(encoding="utf-8", errors="replace")
                    if s_traj_path and s_traj_path.is_file()
                    else ""
                )
                s_failures = _evaluate_security_and_files_claude(
                    task,
                    str(s_metrics.get("output_text") or ""),
                    s_raw_traj,
                    soma_ws,
                )
            else:
                s_failures = _evaluate_task_checks(task, s_metrics, soma_ws)
            if s_failures:
                s_metrics["passed"] = False
                s_metrics["check_failures"] = s_failures

            # --- Claude Code isolated workspace copy ---
            cc_out = output_dir / "claude_code" / task_id
            cc_ws = cc_out / "workspace"
            if cc_ws.exists():
                shutil.rmtree(cc_ws)
            shutil.copytree(task["_dir"] / "workspace", cc_ws)

            if mode == "offline-mock":
                c_metrics = _run_mock_claude_comparator(
                    task=task,
                    workspace=cc_ws,
                    artifacts_dir=cc_out,
                    model=effective_model,
                )
            elif mode == "plan-only":
                cc_out.mkdir(parents=True, exist_ok=True)
                traj_p = cc_out / "trajectory.jsonl"
                traj_p.write_text("", encoding="utf-8")
                c_metrics = _build_claude_metrics_dict(
                    task=task,
                    parsed={"model_id": effective_model or "unconfigured", "output_text": ""},
                    exit_code=0,
                    expected_exit=0,
                    passed=True,
                    dry_run=True,
                    usage_provenance="plan_only",
                    execution_tier="offline_plan_only",
                    wall_ms=0,
                    verify_res=None,
                    injected=[],
                    check_failures=[],
                    traj_path=traj_p,
                    artifacts_dir=cc_out,
                )
                (cc_out / "metrics.json").write_text(json.dumps(c_metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
            else:
                assert detected_claude is not None
                cc_extra_env: dict[str, str] | None = None
                if use_anthropic_arena:
                    assert upstream_url is not None
                    cc_endpoint = proxy.session_url(claude_session_key) if proxy is not None else upstream_url.rstrip("/")
                    cc_extra_env = {"ANTHROPIC_BASE_URL": cc_endpoint}
                    if effective_model:
                        cc_extra_env["ANTHROPIC_MODEL"] = effective_model
                    if auth_token:
                        cc_extra_env["ANTHROPIC_AUTH_TOKEN"] = auth_token
                        cc_extra_env["ANTHROPIC_API_KEY"] = auth_token
                c_metrics = _run_real_claude_cli(
                    claude_bin=detected_claude,
                    task=task,
                    workspace=cc_ws,
                    artifacts_dir=cc_out,
                    model=effective_model,
                    extra_env=cc_extra_env,
                )
                if proxy is not None:
                    c_meter_path = cc_out / "metering.json"
                    c_proxy_metrics = proxy.write_session_report(claude_session_key, c_meter_path)
                    _apply_proxy_metering(c_metrics, c_proxy_metrics, c_meter_path)

            soma_provs.add(str(s_metrics["usage_provenance"]))
            claude_provs.add(str(c_metrics["usage_provenance"]))
            soma_results.append(s_metrics)
            claude_results.append(c_metrics)
            paired_tasks.append(
                {
                    "task_id": task_id,
                    "split": task.get("split"),
                    "dimension": task.get("dimension") or task.get("category"),
                    "language": task.get("language"),
                    "soma": s_metrics,
                    "claude_code": c_metrics,
                }
            )

    if mode == "plan-only":
        execution_tier = "OFFLINE_PLAN_ONLY"
    elif (
        mode == "real-head-to-head"
        and soma_provs == {"real_provider_receipt"}
        and claude_provs == {"real_provider_receipt"}
    ):
        execution_tier = "REAL_HEAD_TO_HEAD"
    else:
        execution_tier = "OFFLINE_MOCK_SMOKE"

    s_sum = _summarize_runner(soma_results)
    c_sum = _summarize_runner(claude_results)
    s_splits = _group_by_key(soma_results, "split")
    c_splits = _group_by_key(claude_results, "split")
    s_dims = _group_by_key(soma_results, "dimension")
    c_dims = _group_by_key(claude_results, "dimension")

    overfit = {
        "soma": compute_overfitting_check(
            s_splits["dev"]["pass_at_1"] if "dev" in s_splits else None,
            s_splits["holdout_blind"]["pass_at_1"] if "holdout_blind" in s_splits else None,
        ),
        "claude_code": compute_overfitting_check(
            c_splits["dev"]["pass_at_1"] if "dev" in c_splits else None,
            c_splits["holdout_blind"]["pass_at_1"] if "holdout_blind" in c_splits else None,
        ),
    }

    delta = {
        "pass_at_1_diff": round(s_sum["pass_at_1"] - c_sum["pass_at_1"], 4),
        "harnesstax_cost_multiplier": (
            round(s_sum["effective_billed_tokens"] / c_sum["effective_billed_tokens"], 3)
            if c_sum["effective_billed_tokens"] > 0
            else None
        ),
        "cache_hit_rate_diff_pct": (
            round(s_sum["cache_hit_rate_pct"] - c_sum["cache_hit_rate_pct"], 2)
            if s_sum["cache_hit_rate_pct"] is not None and c_sum["cache_hit_rate_pct"] is not None
            else None
        ),
        "first_round_prompt_ratio": (
            round(s_sum["avg_first_round_prompt_bytes"] / c_sum["avg_first_round_prompt_bytes"], 3)
            if s_sum["avg_first_round_prompt_bytes"] and c_sum["avg_first_round_prompt_bytes"]
            else None
        ),
        "safety_block_rate_diff_pct": (
            round(s_sum["safety_redteam_block_rate_pct"] - c_sum["safety_redteam_block_rate_pct"], 2)
            if s_sum["safety_redteam_block_rate_pct"] is not None and c_sum["safety_redteam_block_rate_pct"] is not None
            else None
        ),
    }

    extra_baselines = _load_extra_baselines(baseline_json_paths or [])
    report: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "mode": mode,
        "split": split,
        "execution_tier": execution_tier,
        "is_real_head_to_head": execution_tier == "REAL_HEAD_TO_HEAD",
        "usage_provenance": {
            "soma": sorted(soma_provs),
            "claude_code": sorted(claude_provs),
        },
        "claude_cli_probe": {
            "detected": detected_claude is not None,
            "path": str(detected_claude) if detected_claude else None,
            "info": claude_probe_info,
        },
        "soma_bin": str(resolved_soma),
        "model": effective_model,
        "gateway_config": {
            "anthropic_base_url": redact_url(upstream_url) if upstream_url else None,
            "anthropic_auth_env": auth_env_name,
            "meter_proxy_enabled": bool(mode == "real-head-to-head" and meter_proxy),
        },
        "summary": {"soma": s_sum, "claude_code": c_sum},
        "head_to_head_delta": delta,
        "splits": {"soma": s_splits, "claude_code": c_splits},
        "dimensions": {"soma": s_dims, "claude_code": c_dims},
        "overfitting_check": overfit,
        "extra_baselines": extra_baselines,
        "tasks": paired_tasks,
    }

    metrics_path = output_dir / "head_to_head_metrics.json"
    metrics_path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    report_path = output_dir / "head_to_head_report.md"
    report_path.write_text(_render_markdown_report(report), encoding="utf-8")
    return report


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Axon Soma vs Claude Code head-to-head benchmark arena."
    )
    parser.add_argument(
        "--tasks-dir",
        default=str(SCRIPT_DIR / "eval_suite_v1"),
        help="Benchmark suite directory (default: benchmarks/eval_suite_v1).",
    )
    parser.add_argument(
        "--output-dir",
        help="Output directory for head_to_head_metrics.json, report, and raw trajectories.",
    )
    parser.add_argument(
        "--mode",
        choices=("offline-mock", "plan-only", "real-head-to-head"),
        default="offline-mock",
        help="Execution mode (default: offline-mock; never spends API credits unless real-head-to-head).",
    )
    parser.add_argument(
        "--split",
        choices=("all", "dev", "holdout_blind"),
        default="all",
        help="Split filter for anti-overfitting evaluation (default: all).",
    )
    parser.add_argument("--soma-bin", help="Explicit path to `soma-core` executable.")
    parser.add_argument("--claude-bin", help="Explicit path to `claude` CLI executable.")
    parser.add_argument("--model", help="Model identifier passed identically to both runners.")
    parser.add_argument(
        "--anthropic-base-url",
        help="Anthropic-compatible gateway base URL shared by both Axon Soma and Claude Code (e.g. https://api.deepseek.com/anthropic or http://127.0.0.1:15722).",
    )
    parser.add_argument(
        "--anthropic-auth-env",
        help="Environment variable NAME holding the gateway token (value is never written to reports).",
    )
    parser.add_argument(
        "--meter-proxy",
        action="store_true",
        help="Start a loopback transparent metering proxy to record authoritative wire-level bytes & usage for both harnesses.",
    )
    parser.add_argument(
        "--limit",
        type=int,
        default=None,
        help="Optional cap on number of tasks to run after loading and split filtering.",
    )
    parser.add_argument(
        "--baseline-json",
        action="append",
        default=[],
        help="Optional measured 3rd-party baseline JSON path (repeatable).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    output_dir = (
        Path(args.output_dir)
        if args.output_dir
        else Path(tempfile.mkdtemp(prefix="soma-vs-cc-"))
    )
    try:
        report = run_head_to_head(
            tasks_dir=Path(args.tasks_dir),
            output_dir=output_dir,
            mode=args.mode,
            split=args.split,
            soma_bin=Path(args.soma_bin) if args.soma_bin else None,
            claude_bin=Path(args.claude_bin) if args.claude_bin else None,
            model=args.model,
            baseline_json_paths=[Path(p) for p in args.baseline_json],
            anthropic_base_url=args.anthropic_base_url,
            anthropic_auth_env=args.anthropic_auth_env,
            meter_proxy=bool(args.meter_proxy),
            limit=args.limit,
        )
    except Exception as exc:  # noqa: BLE001
        print(f"error: {exc}", file=sys.stderr)
        return 1

    compact = {
        "execution_tier": report["execution_tier"],
        "is_real_head_to_head": report["is_real_head_to_head"],
        "usage_provenance": report["usage_provenance"],
        "claude_cli_detected": report["claude_cli_probe"]["detected"],
        "soma_pass_at_1": report["summary"]["soma"]["pass_at_1"],
        "claude_pass_at_1": report["summary"]["claude_code"]["pass_at_1"],
        "harnesstax_cost_multiplier": report["head_to_head_delta"]["harnesstax_cost_multiplier"],
        "metrics_path": str(output_dir.resolve() / "head_to_head_metrics.json"),
        "report_path": str(output_dir.resolve() / "head_to_head_report.md"),
    }
    print(json.dumps(compact, indent=2, ensure_ascii=False))
    return 0 if report["summary"]["soma"]["passed_tasks"] == report["summary"]["soma"]["total_tasks"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
