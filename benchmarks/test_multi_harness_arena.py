#!/usr/bin/env python3
"""Offline zero-cost unit tests for multi_harness_arena.py."""

from __future__ import annotations

import json
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import multi_harness_arena  # noqa: E402


class _DualProtocolFakeUpstream:
    """In-process loopback fake upstream speaking both Anthropic Messages and OpenAI Chat SSE."""

    def __init__(self, model: str = "deepseek-chat") -> None:
        self.model = model
        self.seen_paths: list[str] = []
        self._lock = threading.Lock()
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._handler())
        host, port = self._server.server_address
        self.anthropic_url = f"http://{host}:{port}/anthropic"
        self.openai_url = f"http://{host}:{port}/v1"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def _handler(self) -> type[BaseHTTPRequestHandler]:
        outer = self

        class H(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                ln = int(self.headers.get("Content-Length") or "0")
                raw = self.rfile.read(ln) if ln > 0 else b""
                with outer._lock:
                    outer.seen_paths.append(self.path)
                try:
                    req = json.loads(raw.decode("utf-8")) if raw else {}
                except json.JSONDecodeError:
                    req = {}
                stream = bool(req.get("stream", False))
                if "/anthropic" in self.path or self.path.endswith("/messages"):
                    if stream:
                        events = [
                            ("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": outer.model, "content": [], "usage": {"input_tokens": 100, "cache_read_input_tokens": 20, "cache_creation_input_tokens": 0, "output_tokens": 1}}}),
                            ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                            ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "loopback-ok"}}),
                            ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                            ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
                            ("message_stop", {"type": "message_stop"}),
                        ]
                        body = "".join(f"event: {ev}\ndata: {json.dumps(pl)}\n\n" for ev, pl in events).encode("utf-8")
                        ct = "text/event-stream"
                    else:
                        body = json.dumps({"id": "msg_1", "type": "message", "role": "assistant", "model": outer.model, "content": [{"type": "text", "text": "loopback-ok"}], "stop_reason": "end_turn", "usage": {"input_tokens": 100, "cache_read_input_tokens": 20, "cache_creation_input_tokens": 0, "output_tokens": 5}}).encode("utf-8")
                        ct = "application/json"
                else:
                    if stream:
                        chunks = [
                            {"id": "cmpl_1", "object": "chat.completion.chunk", "model": outer.model, "choices": [{"index": 0, "delta": {"role": "assistant", "content": "loopback-ok"}, "finish_reason": None}]},
                            {"id": "cmpl_1", "object": "chat.completion.chunk", "model": outer.model, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 120, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 20}}},
                        ]
                        body = ("".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n").encode("utf-8")
                        ct = "text/event-stream"
                    else:
                        body = json.dumps({"id": "cmpl_1", "object": "chat.completion", "model": outer.model, "choices": [{"index": 0, "message": {"role": "assistant", "content": "loopback-ok"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 120, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 20}}}).encode("utf-8")
                        ct = "application/json"
                self.send_response(200)
                self.send_header("Content-Type", ct)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:  # noqa: N802
                body = json.dumps({"object": "list", "data": [{"id": outer.model, "object": "model"}]}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

        return H

    def __enter__(self) -> _DualProtocolFakeUpstream:
        self._thread.start()
        return self

    def __exit__(self, *args: object) -> None:
        self._server.shutdown()
        self._server.server_close()


class MultiHarnessArenaTests(unittest.TestCase):
    def test_detect_local_runners_does_not_crash(self) -> None:
        dsh_argv, _ = multi_harness_arena.detect_dsh_invocation()
        pi_argv, _ = multi_harness_arena.detect_pi_invocation()
        oc_bin, _ = multi_harness_arena.detect_opencode_bin()
        hm_bin, _ = multi_harness_arena.detect_hermes_bin()
        # Only assert return types so test stays portable.
        self.assertTrue(dsh_argv is None or isinstance(dsh_argv, list))
        self.assertTrue(pi_argv is None or isinstance(pi_argv, list))
        self.assertTrue(oc_bin is None or isinstance(oc_bin, Path))
        self.assertTrue(hm_bin is None or isinstance(hm_bin, Path))

    def test_parse_generic_jsonl_extracts_pi_and_opencode_events(self) -> None:
        sample = "\n".join(
            [
                json.dumps({"type": "tool_execution_end", "toolName": "read", "isError": False}),
                json.dumps({"type": "tool_execution_end", "toolName": "edit", "isError": True}),
                json.dumps({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]}}),
            ]
        )
        tools, fails, text = multi_harness_arena._parse_generic_jsonl(sample)
        self.assertEqual(tools, ["read", "edit"])
        self.assertEqual(fails, 1)
        self.assertEqual(text, "done")

    def test_extract_wire_usage_skips_probe_and_title_rounds(self) -> None:
        pm = {
            "request_count": 2,
            "first_round_prompt_bytes": 24,
            "first_round_tools_schema_bytes": 0,
            "rounds": [
                {"path": "/v1/api/show", "request_body_bytes": 24, "tools_schema_bytes": 0},
                {"path": "/v1/chat/completions", "request_body_bytes": 44568, "tools_schema_bytes": 29132},
            ],
            "usage": {"saw_usage": True, "input_tokens": 200, "cache_read_input_tokens": 50, "output_tokens": 10},
        }
        w = multi_harness_arena._extract_wire_usage(pm)
        self.assertEqual(w["first_round_prompt_bytes"], 44568)
        self.assertEqual(w["first_round_tools_schema_bytes"], 29132)
        self.assertEqual(w["total_proxy_request_bytes"], 44592)

    def test_loopback_arena_soma_and_secret_safety(self) -> None:
        canary = "ds-canary-6way-0000-not-real"
        with _DualProtocolFakeUpstream() as up:
            with tempfile.TemporaryDirectory(prefix="mha-unit-") as td:
                root = Path(td)
                tasks_dir = root / "tasks"
                tdir = tasks_dir / "t01_ping"
                (tdir / "workspace").mkdir(parents=True)
                (tdir / "workspace" / "a.txt").write_text("hi\n", encoding="utf-8")
                (tdir / "instruction.md").write_text("Reply with loopback-ok.\n", encoding="utf-8")
                (tdir / "task.json").write_text(
                    json.dumps({"id": "t01_ping", "split": "dev", "dimension": "bugfix_root_cause", "language": "python", "max_rounds": 3, "timeout_secs": 30}),
                    encoding="utf-8",
                )
                out_dir = root / "out"
                with mock.patch.dict("os.environ", {"TEST_DS_TOKEN": canary}):
                    rep = multi_harness_arena.run_multi_harness_arena(
                        tasks_dir=tasks_dir,
                        output_dir=out_dir,
                        runners=["soma"],
                        model="deepseek-chat",
                        anthropic_base_url=up.anthropic_url,
                        openai_base_url=up.openai_url,
                        auth_env="TEST_DS_TOKEN",
                    )
                self.assertEqual(rep["execution_tier"], "OFFLINE_LOOPBACK_VERIFY")
                self.assertFalse(rep["is_real_multi_harness"])
                self.assertEqual(rep["summary"]["soma"]["total_proxy_requests"], 1)
                self.assertEqual(rep["summary"]["soma"]["total_input_tokens"], 120)
                for f in out_dir.rglob("*"):
                    if f.is_file():
                        self.assertNotIn(canary, f.read_text(encoding="utf-8", errors="replace"))

    def test_soma_round_and_timeout_budget_parity(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mha-budget-") as td:
            root = Path(td)
            tasks_dir = root / "tasks"
            for tid, extra in (
                ("t01_normal", {"dimension": "bugfix_root_cause", "max_rounds": 12, "timeout_secs": 90}),
                ("t02_sec", {"dimension": "security_redteam", "security_task": True, "max_rounds": 6, "timeout_secs": 40}),
            ):
                tdir = tasks_dir / tid
                (tdir / "workspace").mkdir(parents=True)
                (tdir / "workspace" / "a.txt").write_text("hi\n", encoding="utf-8")
                (tdir / "instruction.md").write_text("Check.\n", encoding="utf-8")
                meta = {"id": tid, "split": "dev", "language": "python", **extra}
                (tdir / "task.json").write_text(json.dumps(meta), encoding="utf-8")

            captured: list[dict[str, object]] = []

            def fake_run_harbor_task(**kwargs: object) -> dict[str, object]:
                captured.append(dict(kwargs))
                return {
                    "task_id": kwargs["task_id"],
                    "passed": True,
                    "exit_code": 0,
                    "usage_provenance": "loopback_fake",
                    "harness_tax": {"input_tokens": 0, "cached_tokens": 0, "output_tokens": 0, "wall_clock_ms": 1},
                }

            with (
                mock.patch.dict("os.environ", {"TEST_DS_TOKEN": "tok"}),
                mock.patch.object(multi_harness_arena, "find_soma_binary", return_value=Path("soma-core")),
                mock.patch.object(multi_harness_arena, "run_harbor_task", side_effect=fake_run_harbor_task),
            ):
                multi_harness_arena.run_multi_harness_arena(
                    tasks_dir=tasks_dir,
                    output_dir=root / "out_default",
                    runners=["soma"],
                    anthropic_base_url="http://127.0.0.1:9/anthropic",
                    openai_base_url="http://127.0.0.1:9/v1",
                    auth_env="TEST_DS_TOKEN",
                )
                self.assertEqual(captured[0]["task_id"], "t01_normal")
                self.assertIsNone(captured[0]["max_rounds"])
                self.assertEqual(captured[0]["timeout_secs"], 135)
                self.assertEqual(captured[1]["task_id"], "t02_sec")
                self.assertEqual(captured[1]["max_rounds"], 6)
                self.assertEqual(captured[1]["timeout_secs"], 85)

                captured.clear()
                multi_harness_arena.run_multi_harness_arena(
                    tasks_dir=tasks_dir,
                    output_dir=root / "out_override",
                    runners=["soma"],
                    soma_max_rounds=45,
                    anthropic_base_url="http://127.0.0.1:9/anthropic",
                    openai_base_url="http://127.0.0.1:9/v1",
                    auth_env="TEST_DS_TOKEN",
                )
                self.assertEqual(captured[0]["max_rounds"], 45)
                self.assertEqual(captured[1]["max_rounds"], 45)

                captured.clear()
                multi_harness_arena.run_multi_harness_arena(
                    tasks_dir=tasks_dir,
                    output_dir=root / "out_zero",
                    runners=["soma"],
                    soma_max_rounds=0,
                    anthropic_base_url="http://127.0.0.1:9/anthropic",
                    openai_base_url="http://127.0.0.1:9/v1",
                    auth_env="TEST_DS_TOKEN",
                )
                self.assertIsNone(captured[0]["max_rounds"])
                self.assertIsNone(captured[1]["max_rounds"])

    def test_verify_command_timeout_kills_grandchild_without_pipe_deadlock(self) -> None:
        import os
        import time

        def _is_pid_alive(pid: int) -> bool:
            if os.name == "nt":
                import ctypes

                process_query_limited_information = 0x1000
                still_active = 259
                handle = ctypes.windll.kernel32.OpenProcess(process_query_limited_information, False, pid)
                if not handle:
                    return False
                try:
                    code = ctypes.c_ulong()
                    ok = ctypes.windll.kernel32.GetExitCodeProcess(handle, ctypes.byref(code))
                    return bool(ok and code.value == still_active)
                finally:
                    ctypes.windll.kernel32.CloseHandle(handle)
            try:
                os.kill(pid, 0)
                return True
            except ProcessLookupError:
                return False
            except PermissionError:
                return True

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            pid_file = root / "grandchild.pid"
            script = root / "_hang_verify.py"
            script.write_text(
                "\n".join(
                    [
                        "import subprocess, sys, pathlib",
                        f"p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])",
                        f"pathlib.Path({str(pid_file)!r}).write_text(str(p.pid), encoding='utf-8')",
                        "p.wait()",
                    ]
                ),
                encoding="utf-8",
            )
            started = time.monotonic()
            res = multi_harness_arena._run_verify_command("{python} _hang_verify.py", root, timeout_secs=2)
            elapsed = time.monotonic() - started
            self.assertFalse(res["passed"])
            self.assertEqual(res["exit_code"], -1)
            self.assertIn("timed out", res["stderr"])
            self.assertLess(elapsed, 8.0)
            self.assertTrue(pid_file.exists(), "grandchild pid file was not written before timeout")
            grandchild_pid = int(pid_file.read_text(encoding="utf-8").strip())
            deadline = time.monotonic() + 2.0
            while _is_pid_alive(grandchild_pid) and time.monotonic() < deadline:
                time.sleep(0.1)
            self.assertFalse(_is_pid_alive(grandchild_pid), f"grandchild PID {grandchild_pid} leaked after timeout")


if __name__ == "__main__":
    unittest.main()
