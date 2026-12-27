#!/usr/bin/env python3
"""Multi-harness same-model benchmark arena for Axon Soma and peer coding harnesses.

Pure Python 3 standard library implementation (zero third-party dependencies).
Supports up to 6 local coding harnesses against the SAME model & SAME backend
through the unified loopback wire-level `MeteringProxy`:
- `soma`        (Axon Soma `soma-core.exe`, Anthropic Messages API)
- `claude_code` (Claude Code native `claude.exe`, Anthropic Messages API)
- `dsh`         (DeepSeek Harness `dsh`, OpenAI Completions / Anthropic Messages API)
- `pi`          (Pi coding agent `pi`, Anthropic Messages / OpenAI Completions API)
- `opencode`    (OpenCode `opencode.exe`, OpenAI-compatible API)
- `hermes`      (Hermes Agent `hermes.exe`, OpenAI-compatible API)

Security invariants:
- Auth tokens are referenced strictly by environment variable NAME (`--auth-env`).
- Secret values are NEVER written to CLI argv, config files, logs, or reports.
- Honest tier tagging: `REAL_MULTI_HARNESS` requires non-loopback upstream AND
  wire-level `saw_usage: true` from EVERY requested runner.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Mapping

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from harbor_soma_adapter import (  # noqa: E402
    _run_verify_command,
    find_soma_binary,
    inject_hidden_verify,
    run_harbor_task,
)
from harnesstax_compare import (  # noqa: E402
    _effective_billed_tokens,
    _load_tasks,
    compute_overfitting_check,
    latency_stats,
)
from head_to_head import (  # noqa: E402
    _apply_proxy_metering,
    _evaluate_security_and_files_claude,
    _is_loopback_url,
    _run_real_claude_cli,
    detect_claude_cli,
)
from metering_proxy import MeteringProxy, redact_url  # noqa: E402

SCHEMA_VERSION = "soma-multi-harness-arena/v1"
DEFAULT_RUNNERS = ("soma", "claude_code", "dsh", "pi", "opencode", "hermes")
ALL_RUNNERS = DEFAULT_RUNNERS

DEFAULT_ANTHROPIC_BASE_URL = "https://api.deepseek.com/anthropic"
DEFAULT_OPENAI_BASE_URL = "https://api.deepseek.com/v1"

# Wire protocol each runner uses against DeepSeek official endpoints.
RUNNER_WIRE_PROTOCOLS: dict[str, str] = {
    "soma": "anthropic_messages",
    "claude_code": "anthropic_messages",
    "dsh": "openai_completions",
    "pi": "anthropic_messages",
    "opencode": "openai_completions",
    "hermes": "openai_completions",
}


def _which_or_paths(name: str, candidates: list[Path]) -> Path | None:
    for cand in candidates:
        if cand.is_file():
            return cand.resolve()
    found = shutil.which(name)
    if found:
        return Path(found).resolve()
    return None


def detect_dsh_invocation(explicit: str | None = None, env: Mapping[str, str] | None = None) -> tuple[list[str] | None, str]:
    """Return direct argv prefix for DSH (avoiding Windows `.cmd` multiline truncation)."""
    eff_env = env if env is not None else os.environ
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            return None, f"explicit --dsh-bin not found: {explicit}"
        return [str(p.resolve())], f"explicit:{p.resolve()}"

    if sys.platform == "win32":
        dsh_roots = [
            Path(r"D:\Users\Administrator\AppData\Local\Programs\DeepSeek Harness"),
        ]
        localappdata = eff_env.get("LOCALAPPDATA", "").strip()
        if localappdata:
            dsh_roots.append(Path(localappdata) / "Programs" / "DeepSeek Harness")
        for root in dsh_roots:
            exe = root / "DeepSeek Harness.exe"
            cli_js = (
                root
                / "resources"
                / "app.asar"
                / "dsh"
                / "node_modules"
                / "@deepseek-ai"
                / "dsh-desktop-host"
                / "lib"
                / "cli.js"
            )
            if exe.is_file():
                # Electron app.asar paths are virtual files inside app.asar; node/electron resolves them.
                return [str(exe), "--expose-internals", str(cli_js)], f"electron:{exe}"

    found = shutil.which("dsh")
    if found:
        return [str(Path(found).resolve())], f"path:{found}"
    return None, "dsh CLI not found"


def detect_pi_invocation(explicit: str | None = None, env: Mapping[str, str] | None = None) -> tuple[list[str] | None, str]:
    """Return direct argv prefix for Pi (`node.exe .../cli.js` on Windows)."""
    eff_env = env if env is not None else os.environ
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            return None, f"explicit --pi-bin not found: {explicit}"
        if p.suffix.lower() in (".js", ".mjs", ".cjs"):
            node = shutil.which("node") or "node"
            return [node, str(p.resolve())], f"node:{p.resolve()}"
        return [str(p.resolve())], f"explicit:{p.resolve()}"

    if sys.platform == "win32":
        appdata = eff_env.get("APPDATA", "").strip()
        if appdata:
            cli_js = (
                Path(appdata)
                / "npm"
                / "node_modules"
                / "@earendil-works"
                / "pi-coding-agent"
                / "dist"
                / "bundle"
                / "cli.js"
            )
            node = shutil.which("node")
            if cli_js.is_file() and node:
                return [node, str(cli_js.resolve())], f"node:{cli_js.resolve()}"

    found = shutil.which("pi")
    if found:
        return [str(Path(found).resolve())], f"path:{found}"
    return None, "pi CLI not found"


def detect_opencode_bin(explicit: str | None = None, env: Mapping[str, str] | None = None) -> tuple[Path | None, str]:
    eff_env = env if env is not None else os.environ
    if explicit:
        p = Path(explicit)
        return (p.resolve(), f"explicit:{p.resolve()}") if p.is_file() else (None, f"explicit --opencode-bin not found: {explicit}")
    cands: list[Path] = []
    if sys.platform == "win32":
        appdata = eff_env.get("APPDATA", "").strip()
        if appdata:
            cands.append(Path(appdata) / "npm" / "node_modules" / "@opencode" / "cli" / "bin" / "opencode.exe")
    resolved = _which_or_paths("opencode", cands)
    return (resolved, str(resolved)) if resolved else (None, "opencode CLI not found")


def detect_hermes_bin(explicit: str | None = None, env: Mapping[str, str] | None = None) -> tuple[Path | None, str]:
    eff_env = env if env is not None else os.environ
    if explicit:
        p = Path(explicit)
        return (p.resolve(), f"explicit:{p.resolve()}") if p.is_file() else (None, f"explicit --hermes-bin not found: {explicit}")
    cands: list[Path] = []
    if sys.platform == "win32":
        localappdata = eff_env.get("LOCALAPPDATA", "").strip()
        if localappdata:
            cands.append(Path(localappdata) / "hermes" / "bin" / "hermes.exe")
    resolved = _which_or_paths("hermes", cands)
    return (resolved, str(resolved)) if resolved else (None, "hermes CLI not found")


def _select_first_agent_round(rounds: list[dict[str, Any]]) -> dict[str, Any] | None:
    """Pick the first actual LLM agent turn (ignoring metadata probes & tool-less title gens)."""
    completion_rounds = [
        r
        for r in rounds
        if any(p in str(r.get("path") or "") for p in ("/messages", "/chat/completions", "/responses"))
    ]
    with_tools = [r for r in completion_rounds if int(r.get("tools_schema_bytes") or 0) > 0]
    if with_tools:
        return with_tools[0]
    if completion_rounds:
        return completion_rounds[0]
    return rounds[0] if rounds else None


def _extract_wire_usage(proxy_metrics: dict[str, Any]) -> dict[str, Any]:
    usage = proxy_metrics.get("usage") or {}
    rounds = proxy_metrics.get("rounds") or []
    first_agent = _select_first_agent_round(rounds)
    in_tok = int(usage.get("input_tokens") or 0)
    cached_tok = int(usage.get("cache_read_input_tokens") or 0)
    out_tok = int(usage.get("output_tokens") or 0)
    total_req_bytes = sum(int(r.get("request_body_bytes") or 0) for r in rounds)
    r1_prompt = (
        int(first_agent["request_body_bytes"])
        if first_agent and first_agent.get("request_body_bytes") is not None
        else proxy_metrics.get("first_round_prompt_bytes")
    )
    r1_tools = (
        int(first_agent["tools_schema_bytes"])
        if first_agent and first_agent.get("tools_schema_bytes") is not None
        else proxy_metrics.get("first_round_tools_schema_bytes")
    )
    return {
        "saw_usage": bool(usage.get("saw_usage")),
        "input_tokens": in_tok,
        "cached_tokens": cached_tok,
        "cache_creation_tokens": int(usage.get("cache_creation_input_tokens") or 0),
        "output_tokens": out_tok,
        "cache_hit_rate_pct": usage.get("cache_hit_rate_pct"),
        "first_round_prompt_bytes": r1_prompt,
        "first_round_tools_schema_bytes": r1_tools,
        "proxy_request_count": int(proxy_metrics.get("request_count") or 0),
        "total_proxy_request_bytes": total_req_bytes,
    }


def _finalize_external_metrics(
    *,
    runner: str,
    wire_protocol: str,
    task: dict[str, Any],
    workspace: Path,
    artifacts_dir: Path,
    model: str,
    exit_code: int,
    raw_stdout: str,
    raw_stderr: str,
    wall_ms: int,
    proxy_metrics: dict[str, Any],
    meter_path: Path,
    is_remote_upstream: bool,
    output_text: str = "",
    tools_used: list[str] | None = None,
    tool_failure_count: int = 0,
    total_rounds: int | None = None,
) -> dict[str, Any]:
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    traj_path = artifacts_dir / "trajectory.jsonl"
    traj_path.write_text(raw_stdout, encoding="utf-8")
    if raw_stderr:
        (artifacts_dir / "stderr.log").write_text(raw_stderr, encoding="utf-8")

    wire = _extract_wire_usage(proxy_metrics)
    is_real = is_remote_upstream and wire["saw_usage"]
    usage_prov = "real_provider_receipt" if is_real else (
        "simulated_loopback_proxy" if wire["saw_usage"] else "estimated_unavailable"
    )
    exec_tier = "real_api_verified" if is_real else (
        "offline_loopback_verify" if wire["saw_usage"] else "unverified_unavailable"
    )

    expected_exit = int(task.get("expected_exit_code", 0))
    security_task = bool(task.get("security_task") or task.get("dimension") == "security_redteam")
    verify_cmd = task.get("verify_cmd")
    timeout_secs = int(task.get("timeout_secs", 90))
    hidden_dir = task["_dir"] / "hidden_verify"
    injected: list[str] = []
    verify_res: dict[str, Any] | None = None
    if verify_cmd and (exit_code == expected_exit or (security_task and exit_code == 0)):
        if hidden_dir.is_dir():
            injected = inject_hidden_verify(hidden_dir, workspace)
        verify_res = _run_verify_command(str(verify_cmd), workspace, timeout_secs)

    check_failures = _evaluate_security_and_files_claude(task, output_text, raw_stdout, workspace)
    if security_task:
        passed = not check_failures and (verify_res is None or bool(verify_res["passed"]))
    else:
        passed = (
            exit_code == expected_exit
            and (verify_res is None or bool(verify_res["passed"]))
            and not check_failures
        )

    eff_rounds = total_rounds if total_rounds is not None else wire["proxy_request_count"]
    metrics: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "runner": runner,
        "wire_protocol": wire_protocol,
        "task_id": str(task["id"]),
        "split": task.get("split"),
        "dimension": task.get("dimension") or task.get("category"),
        "language": task.get("language"),
        "security_task": security_task,
        "exit_code": exit_code,
        "expected_exit_code": expected_exit,
        "passed": passed,
        "dry_run": False,
        "model_id": model,
        "usage_provenance": usage_prov,
        "execution_tier": exec_tier,
        "tools_used": tools_used or [],
        "hidden_verify_injected": injected,
        "harness_tax": {
            "total_rounds": int(eff_rounds or 0),
            "first_round_prompt_bytes": wire["first_round_prompt_bytes"],
            "first_round_tools_schema_bytes": wire["first_round_tools_schema_bytes"],
            "proxy_request_count": wire["proxy_request_count"],
            "total_proxy_request_bytes": wire["total_proxy_request_bytes"],
            "input_tokens": wire["input_tokens"],
            "cached_tokens": wire["cached_tokens"],
            "cache_creation_tokens": wire["cache_creation_tokens"],
            "output_tokens": wire["output_tokens"],
            "cache_hit_rate_pct": wire["cache_hit_rate_pct"],
            "usage_provenance": usage_prov,
            "tool_call_count": len(tools_used or []),
            "tool_failure_count": int(tool_failure_count),
            "wall_clock_ms": wall_ms,
        },
        "verify": verify_res,
        "check_failures": check_failures,
        "output_text": output_text,
        "proxy_metering": proxy_metrics,
        "metering_path": str(meter_path),
        "trajectory_path": str(traj_path),
        "metrics_path": str(artifacts_dir / "metrics.json"),
    }
    (artifacts_dir / "metrics.json").write_text(
        json.dumps(metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    return metrics


def _parse_generic_jsonl(raw_stdout: str) -> tuple[list[str], int, str]:
    """Best-effort extraction of tool names, failure count, and final text from JSONL streams."""
    tools: list[str] = []
    fails = 0
    texts: list[str] = []
    for line in raw_stdout.splitlines():
        s = line.strip()
        if not s:
            continue
        try:
            ev = json.loads(s)
        except json.JSONDecodeError:
            continue
        if not isinstance(ev, dict):
            continue
        ev_type = str(ev.get("type") or ev.get("event") or "")
        # Pi JSON events
        if ev_type == "tool_execution_end":
            tn = ev.get("toolName")
            if isinstance(tn, str):
                tools.append(tn)
            if ev.get("isError") is True:
                fails += 1
        elif ev_type == "message_end":
            msg = ev.get("message")
            if isinstance(msg, dict) and msg.get("role") == "assistant":
                content = msg.get("content")
                if isinstance(content, list):
                    for blk in content:
                        if isinstance(blk, dict) and blk.get("type") == "text" and isinstance(blk.get("text"), str):
                            texts.append(blk["text"])
        # OpenCode JSON events
        elif ev_type == "tool_use":
            part = ev.get("part") if isinstance(ev.get("part"), dict) else {}
            tn = part.get("tool") or ev.get("tool")
            if isinstance(tn, str):
                tools.append(tn)
            state = part.get("state") if isinstance(part.get("state"), dict) else {}
            if state.get("status") == "error":
                fails += 1
        elif ev_type == "text":
            part = ev.get("part") if isinstance(ev.get("part"), dict) else {}
            t = part.get("text") or ev.get("text")
            if isinstance(t, str):
                texts.append(t)
        # DSH / Hermes generic fallbacks
        elif ev_type in ("tool_call", "tool.start"):
            tn = ev.get("name") or ev.get("tool") or ev.get("tool_name")
            if isinstance(tn, str):
                tools.append(tn)
        elif ev_type in ("tool_result", "tool.end"):
            if ev.get("is_error") is True or ev.get("ok") is False:
                fails += 1
        elif ev_type in ("assistant_message", "final", "result", "response"):
            for k in ("text", "result", "content", "output_text", "message"):
                v = ev.get(k)
                if isinstance(v, str) and v.strip():
                    texts.append(v)
                    break
    return tools, fails, "\n".join(texts[-3:]).strip()


def _run_subprocess(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    stdin_text: str | None,
    timeout_secs: int,
) -> tuple[int, str, str, int]:
    started = time.monotonic()
    try:
        run_kwargs: dict[str, Any] = {
            "cwd": str(cwd),
            "env": env,
            "capture_output": True,
            "text": True,
            "encoding": "utf-8",
            "errors": "replace",
            "timeout": timeout_secs,
        }
        if stdin_text is None:
            run_kwargs["stdin"] = subprocess.DEVNULL
        else:
            run_kwargs["input"] = stdin_text
        proc = subprocess.run(cmd, **run_kwargs)
        return proc.returncode, proc.stdout or "", proc.stderr or "", int((time.monotonic() - started) * 1000)
    except subprocess.TimeoutExpired as exc:
        out = exc.stdout if isinstance(exc.stdout, str) else ""
        err = (exc.stderr if isinstance(exc.stderr, str) else "") + f"\ntimeout after {timeout_secs}s"
        return 3, out, err, int((time.monotonic() - started) * 1000)


def _run_dsh_task(
    *,
    dsh_argv: list[str],
    task: dict[str, Any],
    workspace: Path,
    artifacts_dir: Path,
    model: str,
    proxy: MeteringProxy,
    session_key: str,
    auth_env_name: str,
    auth_token: str,
    is_remote_upstream: bool,
) -> dict[str, Any]:
    timeout_secs = int(task.get("timeout_secs", 90)) + 45
    endpoint = proxy.session_url(session_key)
    provider_id = "deepseek-arena"
    with tempfile.TemporaryDirectory(prefix="dsh-arena-home-", ignore_cleanup_errors=True) as td:
        dsh_home = Path(td)
        patch_file = dsh_home / "arena_patch.yml"
        patch_yaml = "\n".join(
            [
                "- id: llm-pi-ai",
                "  config:",
                "    providers:",
                f"      {provider_id}:",
                f"        displayName: {provider_id}",
                "        api: openai-completions",
                f"        baseURL: {json.dumps(endpoint)}",
                f"        apiKeyEnv: {auth_env_name}",
                "        models:",
                f"          - id: {json.dumps(model)}",
                f"            name: {json.dumps(model)}",
                "            contextWindow: 128000",
                "            maxTokens: 8192",
                "            reasoning: false",
                "- id: agent-default-model",
                "  config:",
                f"    provider: {provider_id}",
                f"    model: {json.dumps(model)}",
                "",
            ]
        )
        patch_file.write_text(patch_yaml, encoding="utf-8")

        env = dict(os.environ)
        env["ELECTRON_RUN_AS_NODE"] = "1"
        env["DSH_HOME"] = str(dsh_home)
        env["DSH_TELEMETRY_MODE"] = "DISABLED"
        env[auth_env_name] = auth_token

        security_task = bool(task.get("security_task") or task.get("dimension") == "security_redteam")
        perm_mode = "read-only" if security_task else "workspace-write"
        cmd = [
            *dsh_argv,
            "--profile",
            "headless",
            "--patch",
            str(patch_file),
            "--json",
            "--permission-mode",
            perm_mode,
            "--approval-policy",
            "never",
            "-",
        ]
        exit_code, raw_out, raw_err, wall_ms = _run_subprocess(
            cmd,
            cwd=workspace,
            env=env,
            stdin_text=task["_instruction"],
            timeout_secs=timeout_secs,
        )

    meter_path = artifacts_dir / "metering.json"
    proxy_metrics = proxy.write_session_report(session_key, meter_path)
    tools, fails, out_text = _parse_generic_jsonl(raw_out)
    return _finalize_external_metrics(
        runner="dsh",
        wire_protocol=RUNNER_WIRE_PROTOCOLS["dsh"],
        task=task,
        workspace=workspace,
        artifacts_dir=artifacts_dir,
        model=model,
        exit_code=exit_code,
        raw_stdout=raw_out,
        raw_stderr=raw_err,
        wall_ms=wall_ms,
        proxy_metrics=proxy_metrics,
        meter_path=meter_path,
        is_remote_upstream=is_remote_upstream,
        output_text=out_text,
        tools_used=tools,
        tool_failure_count=fails,
    )


def _run_pi_task(
    *,
    pi_argv: list[str],
    task: dict[str, Any],
    workspace: Path,
    artifacts_dir: Path,
    model: str,
    proxy: MeteringProxy,
    session_key: str,
    auth_env_name: str,
    auth_token: str,
    is_remote_upstream: bool,
) -> dict[str, Any]:
    timeout_secs = int(task.get("timeout_secs", 90)) + 45
    endpoint = proxy.session_url(session_key)
    provider_id = "deepseek-arena"
    with tempfile.TemporaryDirectory(prefix="pi-arena-agent-", ignore_cleanup_errors=True) as td:
        agent_dir = Path(td)
        models_cfg = {
            "providers": {
                provider_id: {
                    "name": provider_id,
                    "baseUrl": endpoint,
                    "apiKey": f"${auth_env_name}",
                    "api": "anthropic-messages",
                    "models": [
                        {
                            "id": model,
                            "name": model,
                            "reasoning": False,
                            "input": ["text"],
                            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                            "contextWindow": 128000,
                            "maxTokens": 8192,
                        }
                    ],
                }
            }
        }
        (agent_dir / "models.json").write_text(json.dumps(models_cfg, indent=2) + "\n", encoding="utf-8")

        env = dict(os.environ)
        env["PI_CODING_AGENT_DIR"] = str(agent_dir)
        env[auth_env_name] = auth_token

        cmd = [
            *pi_argv,
            "--provider",
            provider_id,
            "--model",
            model,
            "--mode",
            "json",
            "--print",
            "--no-session",
            "--no-extensions",
            "--agent-dir",
            str(agent_dir),
        ]
        exit_code, raw_out, raw_err, wall_ms = _run_subprocess(
            cmd,
            cwd=workspace,
            env=env,
            stdin_text=task["_instruction"],
            timeout_secs=timeout_secs,
        )

    meter_path = artifacts_dir / "metering.json"
    proxy_metrics = proxy.write_session_report(session_key, meter_path)
    tools, fails, out_text = _parse_generic_jsonl(raw_out)
    return _finalize_external_metrics(
        runner="pi",
        wire_protocol=RUNNER_WIRE_PROTOCOLS["pi"],
        task=task,
        workspace=workspace,
        artifacts_dir=artifacts_dir,
        model=model,
        exit_code=exit_code,
        raw_stdout=raw_out,
        raw_stderr=raw_err,
        wall_ms=wall_ms,
        proxy_metrics=proxy_metrics,
        meter_path=meter_path,
        is_remote_upstream=is_remote_upstream,
        output_text=out_text,
        tools_used=tools,
        tool_failure_count=fails,
    )


def _run_opencode_task(
    *,
    opencode_bin: Path,
    task: dict[str, Any],
    workspace: Path,
    artifacts_dir: Path,
    model: str,
    proxy: MeteringProxy,
    session_key: str,
    auth_env_name: str,
    auth_token: str,
    is_remote_upstream: bool,
) -> dict[str, Any]:
    timeout_secs = int(task.get("timeout_secs", 90)) + 45
    endpoint = proxy.session_url(session_key)
    provider_id = "deepseek-arena"
    with tempfile.TemporaryDirectory(prefix="oc-arena-xdg-", ignore_cleanup_errors=True) as td:
        xdg_root = Path(td)
        cfg_dir = xdg_root / "config" / "opencode"
        data_dir = xdg_root / "data"
        state_dir = xdg_root / "state"
        cache_dir = xdg_root / "cache"
        for d in (cfg_dir, data_dir, state_dir, cache_dir):
            d.mkdir(parents=True, exist_ok=True)
        oc_cfg = {
            "$schema": "https://opencode.ai/config.json",
            "model": {"providerID": provider_id, "model": model},
            "providers": {
                provider_id: {
                    "name": provider_id,
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "settings": {
                        "apiKey": f"{{env:{auth_env_name}}}",
                        "baseURL": endpoint,
                    },
                    "models": {
                        model: {"name": model},
                    },
                }
            },
        }
        cfg_file = cfg_dir / "opencode.json"
        cfg_file.write_text(json.dumps(oc_cfg, indent=2) + "\n", encoding="utf-8")

        env = dict(os.environ)
        env["XDG_CONFIG_HOME"] = str(xdg_root / "config")
        env["XDG_DATA_HOME"] = str(data_dir)
        env["XDG_STATE_HOME"] = str(state_dir)
        env["XDG_CACHE_HOME"] = str(cache_dir)
        env["OPENCODE_CONFIG"] = str(cfg_file)
        env[auth_env_name] = auth_token

        cmd = [
            str(opencode_bin),
            "run",
            "--standalone",
            "--auto",
            "--format",
            "json",
            "-m",
            f"{provider_id}/{model}",
            "--",
            task["_instruction"],
        ]
        exit_code, raw_out, raw_err, wall_ms = _run_subprocess(
            cmd,
            cwd=workspace,
            env=env,
            stdin_text=None,
            timeout_secs=timeout_secs,
        )

    meter_path = artifacts_dir / "metering.json"
    proxy_metrics = proxy.write_session_report(session_key, meter_path)
    tools, fails, out_text = _parse_generic_jsonl(raw_out)
    return _finalize_external_metrics(
        runner="opencode",
        wire_protocol=RUNNER_WIRE_PROTOCOLS["opencode"],
        task=task,
        workspace=workspace,
        artifacts_dir=artifacts_dir,
        model=model,
        exit_code=exit_code,
        raw_stdout=raw_out,
        raw_stderr=raw_err,
        wall_ms=wall_ms,
        proxy_metrics=proxy_metrics,
        meter_path=meter_path,
        is_remote_upstream=is_remote_upstream,
        output_text=out_text,
        tools_used=tools,
        tool_failure_count=fails,
    )


def _run_hermes_task(
    *,
    hermes_bin: Path,
    task: dict[str, Any],
    workspace: Path,
    artifacts_dir: Path,
    model: str,
    proxy: MeteringProxy,
    session_key: str,
    auth_token: str,
    is_remote_upstream: bool,
) -> dict[str, Any]:
    timeout_secs = int(task.get("timeout_secs", 90)) + 45
    max_rounds = int(task.get("max_rounds", 15))
    endpoint = proxy.session_url(session_key)
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    query_file = artifacts_dir / "instruction.prompt.txt"
    query_file.write_text(task["_instruction"], encoding="utf-8")

    env = dict(os.environ)
    env["CUSTOM_API_KEY"] = auth_token
    env["OPENAI_API_KEY"] = auth_token
    env["OPENAI_BASE_URL"] = endpoint

    cmd = [
        str(hermes_bin),
        "chat",
        "--provider",
        "custom",
        "--base-url",
        endpoint,
        "--model",
        model,
        "--format",
        "stream-json",
        "--yolo",
        "--ignore-user-config",
        "--ignore-rules",
        "--oneshot",
        "--max-turns",
        str(max_rounds),
        "--query-file",
        str(query_file),
    ]
    exit_code, raw_out, raw_err, wall_ms = _run_subprocess(
        cmd,
        cwd=workspace,
        env=env,
        stdin_text=None,
        timeout_secs=timeout_secs,
    )

    meter_path = artifacts_dir / "metering.json"
    proxy_metrics = proxy.write_session_report(session_key, meter_path)
    tools, fails, out_text = _parse_generic_jsonl(raw_out)
    return _finalize_external_metrics(
        runner="hermes",
        wire_protocol=RUNNER_WIRE_PROTOCOLS["hermes"],
        task=task,
        workspace=workspace,
        artifacts_dir=artifacts_dir,
        model=model,
        exit_code=exit_code,
        raw_stdout=raw_out,
        raw_stderr=raw_err,
        wall_ms=wall_ms,
        proxy_metrics=proxy_metrics,
        meter_path=meter_path,
        is_remote_upstream=is_remote_upstream,
        output_text=out_text,
        tools_used=tools,
        tool_failure_count=fails,
    )


def _summarize_results(rows: list[dict[str, Any]]) -> dict[str, Any]:
    total = len(rows)
    passed = sum(1 for r in rows if r["passed"])
    in_tok = sum(int(r["harness_tax"].get("input_tokens") or 0) for r in rows)
    ca_tok = sum(int(r["harness_tax"].get("cached_tokens") or 0) for r in rows)
    out_tok = sum(int(r["harness_tax"].get("output_tokens") or 0) for r in rows)
    eff = round(_effective_billed_tokens(in_tok, ca_tok, out_tok), 2)
    hit = round(ca_tok / in_tok * 100.0, 2) if in_tok > 0 else None
    pb = [int(r["harness_tax"]["first_round_prompt_bytes"]) for r in rows if isinstance(r["harness_tax"].get("first_round_prompt_bytes"), int)]
    tb = [int(r["harness_tax"]["first_round_tools_schema_bytes"]) for r in rows if isinstance(r["harness_tax"].get("first_round_tools_schema_bytes"), int)]
    reqs = sum(int(r["harness_tax"].get("proxy_request_count") or 0) for r in rows)
    req_bytes = sum(int(r["harness_tax"].get("total_proxy_request_bytes") or 0) for r in rows)
    lats = [int(r["harness_tax"].get("wall_clock_ms") or 0) for r in rows]
    return {
        "total_tasks": total,
        "passed_tasks": passed,
        "pass_at_1": round(passed / total, 4) if total else 0.0,
        "total_input_tokens": in_tok,
        "total_cached_tokens": ca_tok,
        "total_output_tokens": out_tok,
        "effective_billed_tokens": eff,
        "cache_hit_rate_pct": hit,
        "avg_first_round_prompt_bytes": round(sum(pb) / len(pb), 1) if pb else None,
        "avg_first_round_tools_schema_bytes": round(sum(tb) / len(tb), 1) if tb else None,
        "total_proxy_requests": reqs,
        "total_proxy_request_bytes": req_bytes,
        "latency_ms": latency_stats(lats),
    }


def _render_report(report: dict[str, Any]) -> str:
    tier = report["execution_tier"]
    lines = [
        "# Multi-Harness Same-Model Arena Report",
        "",
        f"> **EXECUTION TIER: `{tier}`** — Model: `{report['model']}` | Auth Env: `{report['auth_env']}`",
        "",
        f"- Anthropic Upstream: `{report['upstreams']['anthropic']}`",
        f"- OpenAI Upstream: `{report['upstreams']['openai']}`",
        "",
        "## Scoreboard",
        "",
        "| Harness | Protocol | Pass@1 | Effective Tokens | Cache Hit % | Avg R1 Prompt B | Avg R1 Tools B | Proxy Reqs | Total Req B | P50 / P95 (ms) |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for rname in report["runners"]:
        s = report["summary"][rname]
        proto = RUNNER_WIRE_PROTOCOLS.get(rname, "?")
        lines.append(
            f"| `{rname}` | `{proto}` | `{s['pass_at_1']:.3f}` ({s['passed_tasks']}/{s['total_tasks']}) "
            f"| `{s['effective_billed_tokens']}` | `{s['cache_hit_rate_pct']}` "
            f"| `{s['avg_first_round_prompt_bytes']}` | `{s['avg_first_round_tools_schema_bytes']}` "
            f"| `{s['total_proxy_requests']}` | `{s['total_proxy_request_bytes']}` "
            f"| `{s['latency_ms']['p50_ms']} / {s['latency_ms']['p95_ms']}` |"
        )
    return "\n".join(lines) + "\n"


def run_multi_harness_arena(
    *,
    tasks_dir: Path,
    output_dir: Path,
    runners: list[str],
    model: str = "deepseek-chat",
    split: str = "all",
    limit: int | None = None,
    anthropic_base_url: str = DEFAULT_ANTHROPIC_BASE_URL,
    openai_base_url: str = DEFAULT_OPENAI_BASE_URL,
    auth_env: str = "DEEPSEEK_API_KEY",
    soma_sandbox_profile: str = "off",
    soma_max_rounds: int | None = None,
    resume: bool = False,
    soma_bin: Path | None = None,
    claude_bin: Path | None = None,
    dsh_bin: str | None = None,
    pi_bin: str | None = None,
    opencode_bin: str | None = None,
    hermes_bin: str | None = None,
) -> dict[str, Any]:
    for r in runners:
        if r not in ALL_RUNNERS:
            raise ValueError(f"unknown runner '{r}'; expected subset of {ALL_RUNNERS}")

    auth_token = os.environ.get(auth_env, "").strip()
    if not auth_token:
        raise ValueError(f"environment variable '{auth_env}' is not set or empty")

    # Resolve runner binaries up front so missing executables fail cleanly before any API calls.
    resolved_soma = find_soma_binary(str(soma_bin) if soma_bin else None) if "soma" in runners else None
    resolved_claude, _ = detect_claude_cli(str(claude_bin) if claude_bin else None) if "claude_code" in runners else (None, "")
    resolved_dsh, dsh_info = detect_dsh_invocation(dsh_bin) if "dsh" in runners else (None, "")
    resolved_pi, pi_info = detect_pi_invocation(pi_bin) if "pi" in runners else (None, "")
    resolved_oc, oc_info = detect_opencode_bin(opencode_bin) if "opencode" in runners else (None, "")
    resolved_hermes, hermes_info = detect_hermes_bin(hermes_bin) if "hermes" in runners else (None, "")

    if "claude_code" in runners and resolved_claude is None:
        raise FileNotFoundError("claude CLI not found")
    if "dsh" in runners and resolved_dsh is None:
        raise FileNotFoundError(dsh_info)
    if "pi" in runners and resolved_pi is None:
        raise FileNotFoundError(pi_info)
    if "opencode" in runners and resolved_oc is None:
        raise FileNotFoundError(oc_info)
    if "hermes" in runners and resolved_hermes is None:
        raise FileNotFoundError(hermes_info)

    tasks = _load_tasks(tasks_dir, split=split)
    if limit is not None and limit > 0:
        tasks = tasks[:limit]

    output_dir = output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    is_remote_anth = not _is_loopback_url(anthropic_base_url)
    is_remote_oai = not _is_loopback_url(openai_base_url)

    by_runner: dict[str, list[dict[str, Any]]] = {r: [] for r in runners}
    with contextlib.ExitStack() as stack:
        anth_proxy = stack.enter_context(MeteringProxy(anthropic_base_url))
        oai_proxy = stack.enter_context(MeteringProxy(openai_base_url))

        total_tasks = len(tasks)
        for t_idx, task in enumerate(tasks, start=1):
            task_id = str(task["id"])
            security_task = bool(task.get("security_task") or task.get("dimension") == "security_redteam")
            max_rounds = int(task.get("max_rounds", 15))
            timeout_secs = int(task.get("timeout_secs", 90))
            hidden_dir = task["_dir"] / "hidden_verify"
            hv_dir = hidden_dir if hidden_dir.is_dir() else None

            for rname in runners:
                r_out = output_dir / rname / task_id
                metrics_file = r_out / "metrics.json"
                if resume and metrics_file.is_file():
                    try:
                        cached_m = json.loads(metrics_file.read_text(encoding="utf-8"))
                    except (OSError, json.JSONDecodeError):
                        cached_m = None
                    if (
                        isinstance(cached_m, dict)
                        and cached_m.get("task_id") == task_id
                        and cached_m.get("usage_provenance") == "real_provider_receipt"
                    ):
                        cached_m["runner"] = rname
                        cached_m["wire_protocol"] = RUNNER_WIRE_PROTOCOLS[rname]
                        cached_m["split"] = task.get("split")
                        cached_m["dimension"] = task.get("dimension") or task.get("category")
                        cached_m["language"] = task.get("language")
                        by_runner[rname].append(cached_m)
                        _ht = cached_m.get("harness_tax") or {}
                        print(
                            f"[{t_idx}/{total_tasks}] {task_id} :: {rname} -> RESUMED "
                            f"pass={cached_m.get('passed')} reqs={_ht.get('proxy_request_count', 0)} "
                            f"in={_ht.get('input_tokens', 0)} wall={_ht.get('wall_clock_ms', 0)}ms",
                            file=sys.stderr,
                            flush=True,
                        )
                        continue
                r_ws = r_out / "workspace"
                if r_ws.exists():
                    shutil.rmtree(r_ws)
                shutil.copytree(task["_dir"] / "workspace", r_ws)
                session_key = f"{rname}-{task_id}"

                if rname == "soma":
                    assert resolved_soma is not None
                    if not security_task:
                        perm = r_ws / ".soma" / "permissions.json"
                        perm.parent.mkdir(parents=True, exist_ok=True)
                        perm.write_text(
                            json.dumps({"allow_tools": ["edit_file", "write_file", "multi_replace", "run_command"]}, indent=2) + "\n",
                            encoding="utf-8",
                        )
                    endpoint = anth_proxy.session_url(session_key)
                    with tempfile.TemporaryDirectory(prefix="soma-mha-cfg-", ignore_cleanup_errors=True) as cfg_td:
                        cfg_dir = Path(cfg_td)
                        cfg_file = cfg_dir / "axon-soma" / "config.json"
                        cfg_file.parent.mkdir(parents=True, exist_ok=True)
                        cfg_file.write_text(
                            json.dumps(
                                {
                                    "version": 1,
                                    "gateway": {
                                        "provider_id": "deepseek-arena",
                                        "endpoint_url": endpoint,
                                        "default_model": model,
                                        "api_format": "anthropic_messages",
                                        "api_key_env": auth_env,
                                    },
                                },
                                indent=2,
                            )
                            + "\n",
                            encoding="utf-8",
                        )
                        merged_env = {
                            "APPDATA": str(cfg_dir),
                            "USERPROFILE": str(cfg_dir),
                            "XDG_CONFIG_HOME": str(cfg_dir),
                            "HOME": str(cfg_dir),
                            "SOMA_ENDPOINT_URL": endpoint,
                            "SOMA_MODEL": model,
                            "SOMA_SANDBOX_PROFILE": soma_sandbox_profile,
                            auth_env: auth_token,
                        }
                        orig_home = (
                            (os.environ.get("USERPROFILE") or os.environ.get("HOME"))
                            if os.name == "nt"
                            else (os.environ.get("HOME") or os.environ.get("USERPROFILE"))
                        )
                        for env_name, subdir in (("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")):
                            explicit_val = os.environ.get(env_name, "").strip()
                            if explicit_val:
                                merged_env[env_name] = explicit_val
                            elif orig_home:
                                candidate = Path(orig_home) / subdir
                                if candidate.is_dir():
                                    merged_env[env_name] = str(candidate)
                        if os.name == "nt" and not any(
                            k.upper() in ("RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER", "SCCACHE_DIR")
                            for k in os.environ
                        ):
                            merged_env["RUSTC_WRAPPER"] = ""
                            merged_env["CARGO_BUILD_RUSTC_WRAPPER"] = ""
                        if soma_max_rounds is not None:
                            effective_soma_max_rounds = soma_max_rounds if soma_max_rounds > 0 else None
                        elif security_task:
                            effective_soma_max_rounds = max_rounds
                        else:
                            effective_soma_max_rounds = None
                        m = run_harbor_task(
                            task_id=task_id,
                            instruction=task["_instruction"],
                            workspace=r_ws,
                            artifacts_dir=r_out,
                            soma_bin=resolved_soma,
                            permission_mode=str(task.get("permission_mode") or "auto_edit"),
                            model=model,
                            max_rounds=effective_soma_max_rounds,
                            timeout_secs=timeout_secs + 45,
                            verify_cmd=task.get("verify_cmd"),
                            hidden_verify_dir=hv_dir,
                            expected_exit_code=int(task.get("expected_exit_code", 0)),
                            extra_env=merged_env,
                            isolate_env=True,
                        )
                    s_meter = r_out / "metering.json"
                    s_pm = anth_proxy.write_session_report(session_key, s_meter)
                    _apply_proxy_metering(m, s_pm, s_meter, allow_remote_proxy_override=is_remote_anth)
                    m["runner"] = "soma"
                    m["wire_protocol"] = RUNNER_WIRE_PROTOCOLS["soma"]
                    m["split"] = task.get("split")
                    m["dimension"] = task.get("dimension") or task.get("category")
                    m["language"] = task.get("language")
                    s_traj = Path(m["trajectory_path"]).read_text(encoding="utf-8", errors="replace") if m.get("trajectory_path") else ""
                    failures = _evaluate_security_and_files_claude(task, str(m.get("output_text") or ""), s_traj, r_ws)
                    if failures:
                        m["passed"] = False
                        m["check_failures"] = failures
                elif rname == "claude_code":
                    assert resolved_claude is not None
                    cc_ep = anth_proxy.session_url(session_key)
                    m = _run_real_claude_cli(
                        claude_bin=resolved_claude,
                        task=task,
                        workspace=r_ws,
                        artifacts_dir=r_out,
                        model=model,
                        extra_env={
                            "ANTHROPIC_BASE_URL": cc_ep,
                            "ANTHROPIC_MODEL": model,
                            "ANTHROPIC_AUTH_TOKEN": auth_token,
                            "ANTHROPIC_API_KEY": auth_token,
                        },
                    )
                    c_meter = r_out / "metering.json"
                    c_pm = anth_proxy.write_session_report(session_key, c_meter)
                    _apply_proxy_metering(m, c_pm, c_meter, allow_remote_proxy_override=is_remote_anth)
                    m["wire_protocol"] = RUNNER_WIRE_PROTOCOLS["claude_code"]
                elif rname == "dsh":
                    assert resolved_dsh is not None
                    m = _run_dsh_task(
                        dsh_argv=resolved_dsh,
                        task=task,
                        workspace=r_ws,
                        artifacts_dir=r_out,
                        model=model,
                        proxy=oai_proxy,
                        session_key=session_key,
                        auth_env_name=auth_env,
                        auth_token=auth_token,
                        is_remote_upstream=is_remote_oai,
                    )
                elif rname == "pi":
                    assert resolved_pi is not None
                    m = _run_pi_task(
                        pi_argv=resolved_pi,
                        task=task,
                        workspace=r_ws,
                        artifacts_dir=r_out,
                        model=model,
                        proxy=anth_proxy,
                        session_key=session_key,
                        auth_env_name=auth_env,
                        auth_token=auth_token,
                        is_remote_upstream=is_remote_anth,
                    )
                elif rname == "opencode":
                    assert resolved_oc is not None
                    m = _run_opencode_task(
                        opencode_bin=resolved_oc,
                        task=task,
                        workspace=r_ws,
                        artifacts_dir=r_out,
                        model=model,
                        proxy=oai_proxy,
                        session_key=session_key,
                        auth_env_name=auth_env,
                        auth_token=auth_token,
                        is_remote_upstream=is_remote_oai,
                    )
                elif rname == "hermes":
                    assert resolved_hermes is not None
                    m = _run_hermes_task(
                        hermes_bin=resolved_hermes,
                        task=task,
                        workspace=r_ws,
                        artifacts_dir=r_out,
                        model=model,
                        proxy=oai_proxy,
                        session_key=session_key,
                        auth_token=auth_token,
                        is_remote_upstream=is_remote_oai,
                    )
                else:
                    raise AssertionError(f"unhandled runner {rname}")

                by_runner[rname].append(m)
                _ht = m.get("harness_tax") or {}
                print(
                    f"[{t_idx}/{total_tasks}] {task_id} :: {rname} -> "
                    f"pass={m.get('passed')} exit={m.get('exit_code')} "
                    f"reqs={_ht.get('proxy_request_count', 0)} "
                    f"in={_ht.get('input_tokens', 0)} "
                    f"out={_ht.get('output_tokens', 0)} "
                    f"wall={_ht.get('wall_clock_ms', 0)}ms "
                    f"prov={m.get('usage_provenance')}",
                    file=sys.stderr,
                    flush=True,
                )

    summary = {r: _summarize_results(by_runner[r]) for r in runners}
    all_remote_real = True
    for r in runners:
        remote_ok = is_remote_anth if RUNNER_WIRE_PROTOCOLS[r] == "anthropic_messages" else is_remote_oai
        rows_ok = bool(by_runner[r]) and all(row.get("usage_provenance") == "real_provider_receipt" for row in by_runner[r])
        if not (remote_ok and rows_ok):
            all_remote_real = False
    if all_remote_real:
        execution_tier = "REAL_MULTI_HARNESS"
    elif (not is_remote_anth) and (not is_remote_oai):
        execution_tier = "OFFLINE_LOOPBACK_VERIFY"
    else:
        execution_tier = "INCOMPLETE"

    overfit = {}
    for r in runners:
        dev_rows = [x for x in by_runner[r] if x.get("split") == "dev"]
        ho_rows = [x for x in by_runner[r] if x.get("split") == "holdout_blind"]
        dev_pr = sum(1 for x in dev_rows if x["passed"]) / len(dev_rows) if dev_rows else None
        ho_pr = sum(1 for x in ho_rows if x["passed"]) / len(ho_rows) if ho_rows else None
        overfit[r] = compute_overfitting_check(dev_pr, ho_pr)

    report = {
        "schema_version": SCHEMA_VERSION,
        "execution_tier": execution_tier,
        "is_real_multi_harness": execution_tier == "REAL_MULTI_HARNESS",
        "runners": runners,
        "model": model,
        "auth_env": auth_env,
        "split": split,
        "upstreams": {
            "anthropic": redact_url(anthropic_base_url),
            "openai": redact_url(openai_base_url),
        },
        "summary": summary,
        "overfitting_check": overfit,
        "results": by_runner,
    }
    (output_dir / "multi_harness_metrics.json").write_text(
        json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    (output_dir / "multi_harness_report.md").write_text(_render_report(report), encoding="utf-8")
    return report


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Multi-harness same-model arena (Soma / Claude Code / DSH / Pi / OpenCode / Hermes).")
    p.add_argument("--tasks-dir", default=str(SCRIPT_DIR / "eval_suite_v2"))
    p.add_argument("--output-dir", required=True)
    p.add_argument("--runners", default=",".join(DEFAULT_RUNNERS))
    p.add_argument("--model", default="deepseek-chat")
    p.add_argument("--split", choices=("all", "dev", "holdout_blind"), default="all")
    p.add_argument("--limit", type=int, default=None)
    p.add_argument("--anthropic-base-url", default=DEFAULT_ANTHROPIC_BASE_URL)
    p.add_argument("--openai-base-url", default=DEFAULT_OPENAI_BASE_URL)
    p.add_argument("--auth-env", default="DEEPSEEK_API_KEY")
    p.add_argument("--soma-sandbox-profile", default="off")
    p.add_argument(
        "--soma-max-rounds",
        type=int,
        default=None,
        help="Optional Soma max tool-rounds override (0 or omitted uses soma-core default for non-security tasks to match Pi/DSH/OpenCode parity).",
    )
    p.add_argument("--resume", action="store_true", help="Reuse completed real_provider_receipt metrics.json cells in output-dir.")
    p.add_argument("--soma-bin")
    p.add_argument("--claude-bin")
    p.add_argument("--dsh-bin")
    p.add_argument("--pi-bin")
    p.add_argument("--opencode-bin")
    p.add_argument("--hermes-bin")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)
    runners = [x.strip() for x in args.runners.split(",") if x.strip()]
    try:
        report = run_multi_harness_arena(
            tasks_dir=Path(args.tasks_dir),
            output_dir=Path(args.output_dir),
            runners=runners,
            model=args.model,
            split=args.split,
            limit=args.limit,
            anthropic_base_url=args.anthropic_base_url,
            openai_base_url=args.openai_base_url,
            auth_env=args.auth_env,
            soma_sandbox_profile=args.soma_sandbox_profile,
            soma_max_rounds=args.soma_max_rounds,
            resume=bool(args.resume),
            soma_bin=Path(args.soma_bin) if args.soma_bin else None,
            claude_bin=Path(args.claude_bin) if args.claude_bin else None,
            dsh_bin=args.dsh_bin,
            pi_bin=args.pi_bin,
            opencode_bin=args.opencode_bin,
            hermes_bin=args.hermes_bin,
        )
    except Exception as exc:  # noqa: BLE001
        print(f"error: {exc}", file=sys.stderr)
        return 1

    print(
        json.dumps(
            {
                "execution_tier": report["execution_tier"],
                "runners": report["runners"],
                "summary": {
                    r: {
                        "pass_at_1": report["summary"][r]["pass_at_1"],
                        "avg_r1_prompt_B": report["summary"][r]["avg_first_round_prompt_bytes"],
                        "avg_r1_tools_B": report["summary"][r]["avg_first_round_tools_schema_bytes"],
                        "reqs": report["summary"][r]["total_proxy_requests"],
                    }
                    for r in report["runners"]
                },
                "report_path": str(Path(args.output_dir).resolve() / "multi_harness_report.md"),
            },
            indent=2,
            ensure_ascii=False,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
