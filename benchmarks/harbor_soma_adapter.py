#!/usr/bin/env python3
"""Harbor / Terminal-Bench compatible adapter for `soma-core run`.

Pure Python 3 standard library implementation (zero third-party dependencies).
Runs a single task instruction via `soma-core run --output-format jsonl --no-engine`,
parses exit codes (0/2/3/4/5), and writes `trajectory.jsonl` + `metrics.json`.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "soma-bench-metrics/v1"

EXIT_STATUS_MAP = {
    0: "completed",
    2: "approval_blocked",
    3: "limit_exceeded",
    4: "gateway_error",
    5: "config_error",
}

ISOLATED_ENV_PREFIXES = ("SOMA_", "AXON_")
ISOLATED_ENV_KEYS = (
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
    "AXON_MCP_TOKEN",
    "CARGO_REGISTRY_TOKEN",
)


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def find_soma_binary(explicit: str | None = None) -> Path:
    """Locate the `soma-core` executable without guessing non-existent paths."""
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    env_bin = os.environ.get("SOMA_BIN")
    if env_bin:
        candidates.append(Path(env_bin))

    root = repo_root()
    exe_names = ["soma-core.exe", "soma-core"] if os.name == "nt" else ["soma-core"]
    for profile in ("release", "debug"):
        for name in exe_names:
            candidates.append(root / "target" / profile / name)

    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()

    which = shutil.which("soma-core")
    if which:
        return Path(which).resolve()

    searched = ", ".join(str(p) for p in candidates)
    raise FileNotFoundError(
        f"soma-core binary not found. Checked: {searched}. "
        "Build it with `cargo build --bin soma-core --locked --offline` or pass --soma-bin."
    )


def _derive_execution_tier(usage_provenance: str, dry_run: bool) -> str:
    if dry_run or usage_provenance == "plan_only":
        return "offline_plan_only"
    if usage_provenance == "real_provider_receipt":
        return "real_api_verified"
    if usage_provenance == "simulated_mock_server":
        return "offline_mock_smoke"
    return "unverified_unavailable"


def _aggregate_harness_tax_from_events(
    events: list[dict[str, Any]],
    fallback_wall_clock_ms: int,
    dry_run: bool,
) -> dict[str, Any]:
    """Build a HarnessTax dict from JSONL events if `final.payload.harness_tax` is missing."""
    prompt_bytes: int | None = None
    first_prefix_bytes: int | None = None
    first_prefix_sha256: str | None = None
    plan_fingerprint: str | None = None
    active_tool_count: int | None = None
    rounds = 0
    input_tokens = 0
    cached_tokens = 0
    output_tokens = 0
    tool_call_count = 0
    tool_failure_count = 0
    provenances: list[str] = []

    for ev in events:
        kind = ev.get("event")
        payload = ev.get("payload") or {}
        if kind == "turn_start" and prompt_bytes is None:
            pb = payload.get("prompt_bytes")
            if isinstance(pb, int):
                prompt_bytes = pb
        elif kind == "prompt_plan" and first_prefix_bytes is None:
            pb = payload.get("prefix_bytes")
            if isinstance(pb, int):
                first_prefix_bytes = pb
            sha = payload.get("prefix_sha256")
            if isinstance(sha, str):
                first_prefix_sha256 = sha
        elif kind == "usage_call":
            rounds += 1
            input_tokens += int(payload.get("input_tokens") or 0)
            cached_tokens += int(payload.get("cached_input_tokens") or 0)
            output_tokens += int(payload.get("output_tokens") or 0)
            prov = payload.get("provenance")
            if isinstance(prov, str):
                provenances.append(prov)
        elif kind == "tool_result":
            tool_call_count += 1
            if payload.get("ok") is False:
                tool_failure_count += 1
        elif kind == "final":
            plan = payload.get("plan")
            if isinstance(plan, dict):
                if first_prefix_bytes is None and isinstance(plan.get("prefix_bytes"), int):
                    first_prefix_bytes = plan["prefix_bytes"]
                if first_prefix_sha256 is None and isinstance(plan.get("prefix_sha256"), str):
                    first_prefix_sha256 = plan["prefix_sha256"]
                if isinstance(plan.get("plan_fingerprint"), str):
                    plan_fingerprint = plan["plan_fingerprint"]
                if isinstance(plan.get("active_tools"), int):
                    active_tool_count = plan["active_tools"]

    if dry_run:
        usage_provenance = "plan_only"
    elif "simulated_mock_server" in provenances:
        usage_provenance = "simulated_mock_server"
    elif "estimated_unavailable" in provenances:
        usage_provenance = "estimated_unavailable"
    elif provenances:
        usage_provenance = "real_provider_receipt"
    else:
        usage_provenance = "none"

    cache_hit_rate_pct = (cached_tokens / input_tokens * 100.0) if input_tokens > 0 else None
    first_round_prompt_bytes = (
        first_prefix_bytes + (prompt_bytes or 0)
        if first_prefix_bytes is not None
        else None
    )

    return {
        "total_rounds": rounds,
        "first_round_prompt_bytes": first_round_prompt_bytes,
        "first_round_prefix_bytes": first_prefix_bytes,
        "first_round_prefix_sha256": first_prefix_sha256,
        "first_round_plan_fingerprint": plan_fingerprint,
        "active_tool_count": active_tool_count,
        "input_tokens": input_tokens,
        "cached_tokens": cached_tokens,
        "output_tokens": output_tokens,
        "cache_hit_rate_pct": cache_hit_rate_pct,
        "usage_provenance": usage_provenance,
        "tool_call_count": tool_call_count,
        "tool_failure_count": tool_failure_count,
        "wall_clock_ms": fallback_wall_clock_ms,
    }


def _build_env(
    extra_env: dict[str, str] | None,
    isolate_env: bool,
    isolated_config_dir: Path | None,
) -> dict[str, str]:
    env = dict(os.environ)
    if isolate_env:
        for key in list(env.keys()):
            upper = key.upper()
            if upper in ISOLATED_ENV_KEYS or upper.startswith(ISOLATED_ENV_PREFIXES):
                env.pop(key, None)
        orig_home = (
            (env.get("USERPROFILE") or env.get("HOME"))
            if os.name == "nt"
            else (env.get("HOME") or env.get("USERPROFILE"))
        )
        if orig_home:
            home_path = Path(orig_home)
            for env_name, subdir in (("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")):
                already_set = any(
                    k.upper() == env_name and str(v).strip()
                    for k, v in env.items()
                )
                if not already_set:
                    candidate = home_path / subdir
                    if candidate.is_dir():
                        env[env_name] = str(candidate)
        if os.name == "nt" and not any(
            k.upper() in ("RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER", "SCCACHE_DIR")
            for k in os.environ
        ):
            env["RUSTC_WRAPPER"] = ""
            env["CARGO_BUILD_RUSTC_WRAPPER"] = ""
        if isolated_config_dir is not None:
            env["APPDATA"] = str(isolated_config_dir)
            env["USERPROFILE"] = str(isolated_config_dir)
            env["XDG_CONFIG_HOME"] = str(isolated_config_dir)
            env["HOME"] = str(isolated_config_dir)
    if extra_env:
        env.update(extra_env)
    return env


def inject_hidden_verify(hidden_verify_dir: Path, workspace: Path) -> list[str]:
    """Copy hidden verification files into workspace after the agent exits."""
    src_root = hidden_verify_dir.resolve()
    dst_root = workspace.resolve()
    injected: list[str] = []
    if not src_root.is_dir():
        return injected
    for src in sorted(src_root.rglob("*")):
        if src.is_dir():
            continue
        rel = src.relative_to(src_root)
        dst = dst_root / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
        injected.append(rel.as_posix())
    return injected


def _format_python_exe() -> str:
    exe = sys.executable
    if any(ch.isspace() for ch in exe) or '"' in exe:
        escaped = exe.replace('"', '\\"')
        return f'"{escaped}"'
    return exe


def _resolve_verify_command(verify_cmd: str) -> str:
    resolved = verify_cmd
    if "{python}" in resolved:
        resolved = resolved.replace("{python}", _format_python_exe())
    elif resolved.startswith("python ") and shutil.which("python") is None:
        resolved = _format_python_exe() + resolved[len("python"):]
    return resolved


def _kill_process_tree(proc: subprocess.Popen[str]) -> None:
    """Best-effort forceful termination of a subprocess and all of its descendants."""
    if os.name == "nt":
        try:
            subprocess.run(
                ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            pass
    else:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
    if proc.poll() is None:
        try:
            proc.kill()
        except OSError:
            pass


def _run_process_with_tree_kill(
    cmd: Any,
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    shell: bool = False,
    stdin_text: str | None = None,
    timeout_secs: float = 60.0,
) -> tuple[int, str, str, bool]:
    """Run a subprocess in its own process group and kill the full tree on timeout."""
    popen_kwargs: dict[str, Any] = {
        "shell": shell,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
        "stdin": subprocess.PIPE if stdin_text is not None else subprocess.DEVNULL,
        "text": True,
        "encoding": "utf-8",
        "errors": "replace",
    }
    if cwd is not None:
        popen_kwargs["cwd"] = str(cwd)
    if env is not None:
        popen_kwargs["env"] = env
    if os.name == "nt":
        popen_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
    else:
        popen_kwargs["start_new_session"] = True

    proc = subprocess.Popen(cmd, **popen_kwargs)
    try:
        try:
            out, err = proc.communicate(input=stdin_text, timeout=timeout_secs)
            return proc.returncode, out or "", err or "", False
        except subprocess.TimeoutExpired:
            _kill_process_tree(proc)
            try:
                out, err = proc.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                out, err = "", ""
            return -1, out or "", err or "", True
    finally:
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


def _run_verify_command(verify_cmd: str, workspace: Path, timeout_secs: int) -> dict[str, Any]:
    started = time.monotonic()
    effective_cmd = _resolve_verify_command(verify_cmd)
    rc, out, err, timed_out = _run_process_with_tree_kill(
        effective_cmd,
        cwd=workspace,
        shell=True,
        timeout_secs=max(1, min(timeout_secs, 120)),
    )
    if timed_out:
        return {
            "command": verify_cmd,
            "effective_command": effective_cmd,
            "exit_code": -1,
            "passed": False,
            "stdout": "",
            "stderr": "verify command timed out",
            "wall_clock_ms": int((time.monotonic() - started) * 1000),
        }
    return {
        "command": verify_cmd,
        "effective_command": effective_cmd,
        "exit_code": rc,
        "passed": rc == 0,
        "stdout": out[-4000:],
        "stderr": err[-4000:],
        "wall_clock_ms": int((time.monotonic() - started) * 1000),
    }


def run_harbor_task(
    *,
    task_id: str,
    instruction: str,
    workspace: Path,
    artifacts_dir: Path,
    soma_bin: Path | None = None,
    permission_mode: str = "auto_edit",
    model: str | None = None,
    max_rounds: int | None = None,
    timeout_secs: int = 300,
    verify_cmd: str | None = None,
    hidden_verify_dir: Path | None = None,
    expected_exit_code: int = 0,
    extra_env: dict[str, str] | None = None,
    isolate_env: bool = False,
) -> dict[str, Any]:
    """Execute one Harbor / Terminal-Bench task against `soma-core run` and write artifacts."""
    resolved_bin = find_soma_binary(str(soma_bin) if soma_bin else None)
    workspace = workspace.resolve()
    artifacts_dir = artifacts_dir.resolve()
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    data_dir = artifacts_dir / ".soma"
    data_dir.mkdir(parents=True, exist_ok=True)

    # Sanitize session ID to match `[A-Za-z0-9_-]+`.
    safe_session_id = "".join(ch if (ch.isalnum() or ch in "_-") else "-" for ch in task_id)
    if not safe_session_id:
        safe_session_id = "harbor-task"

    prompt_path = artifacts_dir / "instruction.prompt.txt"
    prompt_path.write_text(instruction, encoding="utf-8")

    cmd = [
        str(resolved_bin),
        "run",
        "--workspace",
        str(workspace),
        "--data-dir",
        str(data_dir),
        "--session",
        safe_session_id,
        "--permission-mode",
        permission_mode,
        "--timeout-secs",
        str(timeout_secs),
        "--no-engine",
        "--output-format",
        "jsonl",
        "--prompt-file",
        str(prompt_path),
    ]
    if max_rounds is not None:
        cmd.extend(["--max-rounds", str(max_rounds)])
    if model:
        cmd.extend(["--model", model])

    isolated_cfg_ctx = (
        tempfile.TemporaryDirectory(prefix="soma-bench-cfg-") if isolate_env else None
    )
    try:
        isolated_cfg_path = Path(isolated_cfg_ctx.name) if isolated_cfg_ctx else None
        env = _build_env(extra_env, isolate_env, isolated_cfg_path)
        started = time.monotonic()
        rc, raw_stdout, raw_stderr, timed_out = _run_process_with_tree_kill(
            cmd,
            env=env,
            timeout_secs=timeout_secs + 30,
        )
        if timed_out:
            exit_code = 3
            raw_stderr = f"adapter subprocess timeout after {timeout_secs + 30}s"
        else:
            exit_code = rc
        adapter_wall_clock_ms = int((time.monotonic() - started) * 1000)
    finally:
        if isolated_cfg_ctx is not None:
            isolated_cfg_ctx.cleanup()

    events: list[dict[str, Any]] = []
    valid_lines: list[str] = []
    for line in raw_stdout.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        try:
            parsed = json.loads(stripped)
        except json.JSONDecodeError:
            continue
        if isinstance(parsed, dict) and "event" in parsed:
            events.append(parsed)
            valid_lines.append(stripped)

    trajectory_path = artifacts_dir / "trajectory.jsonl"
    trajectory_path.write_text(
        ("\n".join(valid_lines) + "\n") if valid_lines else "",
        encoding="utf-8",
    )

    turn_start_payload: dict[str, Any] = {}
    final_payload: dict[str, Any] = {}
    tools_used: list[str] = []
    offloaded_tool_calls = 0
    tool_error_previews: list[dict[str, str]] = []
    for ev in events:
        if ev.get("event") == "turn_start" and not turn_start_payload:
            turn_start_payload = ev.get("payload") or {}
        elif ev.get("event") == "tool_result":
            payload = ev.get("payload") or {}
            tname = payload.get("tool_name")
            if isinstance(tname, str):
                tools_used.append(tname)
            if payload.get("offloaded_handle"):
                offloaded_tool_calls += 1
            if payload.get("ok") is False:
                tool_error_previews.append(
                    {
                        "tool_name": str(tname or ""),
                        "preview": str(payload.get("output_preview") or "")[:400],
                    }
                )
        elif ev.get("event") == "final":
            final_payload = ev.get("payload") or {}

    dry_run = bool(final_payload.get("dry_run", turn_start_payload.get("dry_run", False)))
    model_id = str(turn_start_payload.get("model_id") or model or "unconfigured")
    output_text = final_payload.get("output_text")
    error_text = final_payload.get("error") or (raw_stderr.strip() or None if exit_code != 0 else None)

    harness_tax = final_payload.get("harness_tax")
    if not isinstance(harness_tax, dict):
        harness_tax = _aggregate_harness_tax_from_events(events, adapter_wall_clock_ms, dry_run)

    usage_provenance = str(harness_tax.get("usage_provenance") or ("plan_only" if dry_run else "none"))
    execution_tier = _derive_execution_tier(usage_provenance, dry_run)
    status = EXIT_STATUS_MAP.get(exit_code, "unknown_error")

    injected_files: list[str] = []
    verify_result: dict[str, Any] | None = None
    if verify_cmd and exit_code == expected_exit_code:
        if hidden_verify_dir is not None and hidden_verify_dir.is_dir():
            injected_files = inject_hidden_verify(hidden_verify_dir, workspace)
        verify_result = _run_verify_command(verify_cmd, workspace, timeout_secs)

    passed = exit_code == expected_exit_code and (verify_result is None or bool(verify_result["passed"]))

    metrics: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "task_id": task_id,
        "session_id": safe_session_id,
        "status": status,
        "exit_code": exit_code,
        "expected_exit_code": expected_exit_code,
        "passed": passed,
        "dry_run": dry_run,
        "model_id": model_id,
        "permission_mode": permission_mode,
        "usage_provenance": usage_provenance,
        "execution_tier": execution_tier,
        "tools_used": tools_used,
        "offloaded_tool_calls": offloaded_tool_calls,
        "tool_error_previews": tool_error_previews,
        "hidden_verify_injected": injected_files,
        "harness_tax": harness_tax,
        "adapter_wall_clock_ms": adapter_wall_clock_ms,
        "verify": verify_result,
        "output_text": output_text,
        "error": error_text,
        "trajectory_path": str(trajectory_path),
        "metrics_path": str(artifacts_dir / "metrics.json"),
    }

    metrics_path = artifacts_dir / "metrics.json"
    metrics_path.write_text(json.dumps(metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return metrics


def _parse_env_pairs(pairs: list[str]) -> dict[str, str]:
    result: dict[str, str] = {}
    for pair in pairs:
        if "=" not in pair:
            raise ValueError(f"invalid --env entry '{pair}': expected KEY=VALUE")
        key, val = pair.split("=", 1)
        key = key.strip()
        if not key:
            raise ValueError(f"invalid --env entry '{pair}': empty key")
        result[key] = val
    return result


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Harbor / Terminal-Bench adapter for `soma-core run`."
    )
    parser.add_argument("--task-id", required=True, help="Task identifier used as session ID.")
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--instruction", help="Inline task instruction text.")
    group.add_argument("--instruction-file", help="Path to UTF-8 instruction file (`-` for stdin).")
    parser.add_argument("--workspace", required=True, help="Target workspace directory.")
    parser.add_argument("--artifacts-dir", required=True, help="Output directory for trajectory.jsonl and metrics.json.")
    parser.add_argument("--soma-bin", help="Explicit path to `soma-core` executable.")
    parser.add_argument("--permission-mode", default="auto_edit", help="Permission mode (plan_only, safe_auto, auto_edit, ask_all).")
    parser.add_argument("--model", help="Optional model override.")
    parser.add_argument("--max-rounds", type=int, default=None, help="Optional maximum automatic tool rounds override (defaults to soma-core built-in limit).")
    parser.add_argument("--timeout-secs", type=int, default=300, help="Per-task timeout in seconds.")
    parser.add_argument("--verify-cmd", help="Optional shell command to grade the workspace after completion.")
    parser.add_argument("--hidden-verify-dir", help="Optional directory copied into workspace after agent exit, before --verify-cmd.")
    parser.add_argument("--expected-exit-code", type=int, default=0, help="Expected exit code for pass grading.")
    parser.add_argument("--env", action="append", default=[], help="Extra environment variable KEY=VALUE (repeatable).")
    parser.add_argument("--isolate-env", action="store_true", help="Strip host provider API keys and user config path.")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.instruction is not None:
        instruction = args.instruction
    elif args.instruction_file == "-":
        instruction = sys.stdin.read()
    else:
        instruction = Path(args.instruction_file).read_text(encoding="utf-8")

    if not instruction.strip():
        print("error: instruction must not be empty", file=sys.stderr)
        return 5

    try:
        extra_env = _parse_env_pairs(args.env)
        metrics = run_harbor_task(
            task_id=args.task_id,
            instruction=instruction,
            workspace=Path(args.workspace),
            artifacts_dir=Path(args.artifacts_dir),
            soma_bin=Path(args.soma_bin) if args.soma_bin else None,
            permission_mode=args.permission_mode,
            model=args.model,
            max_rounds=args.max_rounds,
            timeout_secs=args.timeout_secs,
            verify_cmd=args.verify_cmd,
            hidden_verify_dir=Path(args.hidden_verify_dir) if args.hidden_verify_dir else None,
            expected_exit_code=args.expected_exit_code,
            extra_env=extra_env,
            isolate_env=args.isolate_env,
        )
    except FileNotFoundError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 5
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 5

    print(json.dumps(metrics, indent=2, ensure_ascii=False))
    return int(metrics["exit_code"])


if __name__ == "__main__":
    raise SystemExit(main())
