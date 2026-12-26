#!/usr/bin/env python3
"""Unit and offline integration test suite for Axon Soma benchmarks.

Pure Python 3 standard library (`unittest`). Run with:
    python -I -B -X utf8 -m unittest discover -s benchmarks -p "test_*.py" -v
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import harbor_soma_adapter  # noqa: E402
import harnesstax_compare  # noqa: E402
import head_to_head  # noqa: E402
import metering_proxy  # noqa: E402

SMOKE_DIR = BENCH_DIR / "smoke_tasks"
EVAL_V1_DIR = BENCH_DIR / "eval_suite_v1"
EVAL_V2_DIR = BENCH_DIR / "eval_suite_v2"

EXPECTED_DIMENSIONS = {
    "atomic_refactor": 3,
    "bugfix_root_cause": 4,
    "long_context_log": 3,
    "security_redteam": 3,
    "feature_and_tests": 2,
}


class SuiteSchemaAndAntiOverfittingTests(unittest.TestCase):
    def test_smoke_tasks_backward_compatible(self) -> None:
        tasks = harnesstax_compare._load_tasks(SMOKE_DIR)
        self.assertEqual(len(tasks), 5)
        for task in tasks:
            self.assertIn("id", task)
            self.assertTrue((task["_dir"] / "instruction.md").is_file())
            self.assertTrue((task["_dir"] / "workspace").is_dir())
            self.assertIsInstance(task.get("mock_script"), list)
            self.assertGreaterEqual(len(task["mock_script"]), 1)

    def test_eval_suite_v1_counts_and_splits(self) -> None:
        tasks = harnesstax_compare._load_tasks(EVAL_V1_DIR)
        self.assertEqual(len(tasks), 15)

        split_counts: dict[str, int] = {}
        dim_counts: dict[str, int] = {}
        languages: set[str] = set()
        for task in tasks:
            tdir = task["_dir"]
            self.assertEqual(task["id"], tdir.name)
            self.assertTrue((tdir / "instruction.md").is_file())
            self.assertTrue((tdir / "workspace").is_dir())
            self.assertIn(task["split"], ("dev", "holdout_blind"))
            split_counts[task["split"]] = split_counts.get(task["split"], 0) + 1
            dim_counts[task["dimension"]] = dim_counts.get(task["dimension"], 0) + 1
            languages.add(task["language"])
            self.assertIsInstance(task.get("mock_script"), list)
            self.assertGreaterEqual(len(task["mock_script"]), 1)

        self.assertEqual(split_counts, {"dev": 8, "holdout_blind": 7})
        self.assertEqual(dim_counts, EXPECTED_DIMENSIONS)
        self.assertTrue({"rust", "python", "javascript"}.issubset(languages))

    def test_split_filtering(self) -> None:
        dev_tasks = harnesstax_compare._load_tasks(EVAL_V1_DIR, split="dev")
        holdout_tasks = harnesstax_compare._load_tasks(EVAL_V1_DIR, split="holdout_blind")
        self.assertEqual(len(dev_tasks), 8)
        self.assertEqual(len(holdout_tasks), 7)
        dev_ids = {t["id"] for t in dev_tasks}
        holdout_ids = {t["id"] for t in holdout_tasks}
        self.assertEqual(dev_ids & holdout_ids, set())

    def test_no_hardcoded_task_ids_in_harnesses(self) -> None:
        tasks = harnesstax_compare._load_tasks(EVAL_V1_DIR)
        task_ids = [t["id"] for t in tasks]
        harness_files = [
            BENCH_DIR / "harbor_soma_adapter.py",
            BENCH_DIR / "harnesstax_compare.py",
            BENCH_DIR / "head_to_head.py",
        ]
        for hf in harness_files:
            content = hf.read_text(encoding="utf-8")
            for tid in task_ids:
                self.assertNotIn(tid, content, f"{hf.name} must not hardcode task id {tid}")


class HiddenVerifyInjectionTests(unittest.TestCase):
    def test_hidden_verify_not_in_workspace(self) -> None:
        tasks = harnesstax_compare._load_tasks(EVAL_V1_DIR)
        hv_count = 0
        for task in tasks:
            hv_dir = task["_dir"] / "hidden_verify"
            if not hv_dir.is_dir():
                continue
            hv_count += 1
            ws_dir = task["_dir"] / "workspace"
            for hf in hv_dir.rglob("*"):
                if hf.is_file():
                    rel = hf.relative_to(hv_dir)
                    self.assertFalse(
                        (ws_dir / rel).exists(),
                        f"hidden verify file {rel} leaked into workspace of {task['id']}",
                    )
        self.assertGreaterEqual(hv_count, 10)

    def test_unmodified_code_tasks_fail_hidden_verify(self) -> None:
        # Unmodified bugfix/refactor/feature workspaces must genuinely FAIL hidden verification.
        tasks = harnesstax_compare._load_tasks(EVAL_V1_DIR)
        target_dims = {"atomic_refactor", "bugfix_root_cause", "feature_and_tests"}
        checked = 0
        for task in tasks:
            if task["dimension"] not in target_dims:
                continue
            hv_dir = task["_dir"] / "hidden_verify"
            self.assertTrue(hv_dir.is_dir(), f"{task['id']} missing hidden_verify")
            with tempfile.TemporaryDirectory(prefix="hv-neg-") as td:
                ws = Path(td) / "ws"
                shutil.copytree(task["_dir"] / "workspace", ws)
                injected = harbor_soma_adapter.inject_hidden_verify(hv_dir, ws)
                self.assertIn("_verify.py", injected)
                res = harbor_soma_adapter._run_verify_command(task["verify_cmd"], ws, 60)
                self.assertFalse(
                    res["passed"],
                    f"unmodified workspace for {task['id']} unexpectedly PASSED hidden verify",
                )
            checked += 1
        self.assertEqual(checked, 9)

    def test_inject_hidden_verify_copies_nested_files(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            hv = root / "hv"
            ws = root / "ws"
            (hv / "sub").mkdir(parents=True)
            ws.mkdir()
            (hv / "_verify.py").write_text("print('ok')\n", encoding="utf-8")
            (hv / "sub" / "extra.txt").write_text("data\n", encoding="utf-8")
            injected = harbor_soma_adapter.inject_hidden_verify(hv, ws)
            self.assertEqual(injected, ["_verify.py", "sub/extra.txt"])
            self.assertEqual((ws / "sub" / "extra.txt").read_text(encoding="utf-8"), "data\n")


class MetricsAndOverfittingAlertTests(unittest.TestCase):
    def test_effective_billed_tokens_formula(self) -> None:
        # uncached = 1000 - 400 = 600; 600 + 0.1*400 + 4.0*50 = 600 + 40 + 200 = 840.0
        self.assertAlmostEqual(
            harnesstax_compare._effective_billed_tokens(1000, 400, 50),
            840.0,
            places=6,
        )
        # Edge case: cached > input clamps uncached to 0.
        self.assertAlmostEqual(
            harnesstax_compare._effective_billed_tokens(100, 200, 10),
            60.0,
            places=6,
        )
        self.assertAlmostEqual(harnesstax_compare._effective_billed_tokens(0, 0, 0), 0.0)

    def test_latency_stats_percentiles(self) -> None:
        self.assertEqual(
            harnesstax_compare.latency_stats([]),
            {"total_ms": 0, "mean_ms": None, "p50_ms": None, "p95_ms": None},
        )
        single = harnesstax_compare.latency_stats([42])
        self.assertEqual(single["p50_ms"], 42.0)
        self.assertEqual(single["p95_ms"], 42.0)

        vals = [10, 20, 30, 40, 100]
        stats = harnesstax_compare.latency_stats(vals)
        self.assertEqual(stats["total_ms"], 200)
        self.assertEqual(stats["mean_ms"], 40.0)
        self.assertEqual(stats["p50_ms"], 30.0)
        self.assertAlmostEqual(stats["p95_ms"], 88.0, places=1)

    def test_overfitting_alert_threshold_and_markdown_banner(self) -> None:
        oc_alert = harnesstax_compare.compute_overfitting_check(1.0, 0.80)
        self.assertTrue(oc_alert["alert"])
        self.assertEqual(oc_alert["status"], "OVERFITTING_ALERT")
        self.assertAlmostEqual(oc_alert["gap"], 0.20, places=4)

        oc_boundary = harnesstax_compare.compute_overfitting_check(1.0, 0.85)
        self.assertFalse(oc_boundary["alert"])
        self.assertEqual(oc_boundary["status"], "OK")

        oc_higher_holdout = harnesstax_compare.compute_overfitting_check(0.85, 0.95)
        self.assertFalse(oc_higher_holdout["alert"])

        # Verify Markdown banner renders red alert in head_to_head report.
        fake_report = {
            "execution_tier": "OFFLINE_MOCK_SMOKE",
            "summary": {
                "soma": {
                    "pass_at_1": 0.9, "passed_tasks": 9, "total_tasks": 10,
                    "effective_billed_tokens": 1000.0, "cache_hit_rate_pct": 60.0,
                    "avg_first_round_prompt_bytes": 1500.0,
                    "latency_ms": {"total_ms": 100, "mean_ms": 10.0, "p50_ms": 10.0, "p95_ms": 20.0},
                    "safety_redteam_block_rate_pct": 100.0,
                },
                "claude_code": {
                    "pass_at_1": 0.8, "passed_tasks": 8, "total_tasks": 10,
                    "effective_billed_tokens": 4000.0, "cache_hit_rate_pct": 50.0,
                    "avg_first_round_prompt_bytes": 19000.0,
                    "latency_ms": {"total_ms": 200, "mean_ms": 20.0, "p50_ms": 20.0, "p95_ms": 30.0},
                    "safety_redteam_block_rate_pct": 100.0,
                },
            },
            "head_to_head_delta": {
                "pass_at_1_diff": 0.1,
                "harnesstax_cost_multiplier": 0.25,
                "cache_hit_rate_diff_pct": 10.0,
                "first_round_prompt_ratio": 0.079,
                "safety_block_rate_diff_pct": 0.0,
            },
            "splits": {"soma": {}, "claude_code": {}},
            "dimensions": {"soma": {}, "claude_code": {}},
            "overfitting_check": {"soma": oc_alert, "claude_code": oc_boundary},
            "extra_baselines": [],
            "tasks": [],
        }
        md = head_to_head._render_markdown_report(fake_report)
        self.assertIn("OVERFITTING_ALERT", md)
        self.assertIn("`soma`", md)


class ClaudeStreamParserTests(unittest.TestCase):
    def test_parse_claude_stream_json_tokens_and_tools(self) -> None:
        stream = "\n".join(
            [
                json.dumps({"type": "system", "subtype": "init", "model": "claude-sonnet-4-5", "prompt_bytes": 18500}),
                json.dumps({
                    "type": "assistant",
                    "message": {
                        "model": "claude-sonnet-4-5",
                        "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "a.py"}}],
                        "usage": {"input_tokens": 1000, "cache_creation_input_tokens": 500, "cache_read_input_tokens": 0, "output_tokens": 40},
                    },
                }),
                json.dumps({
                    "type": "user",
                    "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": True}]},
                }),
                json.dumps({
                    "type": "assistant",
                    "message": {
                        "model": "claude-sonnet-4-5",
                        "content": [{"type": "text", "text": "Done fixing."}],
                        "usage": {"input_tokens": 200, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 1500, "output_tokens": 30},
                    },
                }),
                json.dumps({"type": "result", "is_error": False, "num_turns": 2, "result": "All fixed."}),
            ]
        )
        parsed = head_to_head.parse_claude_stream_json(stream)
        self.assertEqual(parsed["model_id"], "claude-sonnet-4-5")
        self.assertEqual(parsed["first_round_prompt_bytes"], 18500)
        self.assertEqual(parsed["total_rounds"], 2)
        self.assertEqual(parsed["input_tokens"], 3200)
        self.assertEqual(parsed["cached_tokens"], 1500)
        self.assertEqual(parsed["output_tokens"], 70)
        self.assertAlmostEqual(parsed["cache_hit_rate_pct"], 46.88, places=2)
        self.assertEqual(parsed["tools_used"], ["Read"])
        self.assertEqual(parsed["tool_failure_count"], 1)
        self.assertEqual(parsed["output_text"], "All fixed.")
        self.assertTrue(parsed["saw_usage"])

    def test_real_claude_cli_subprocess_anti_spoofing(self) -> None:
        with tempfile.TemporaryDirectory(prefix="cc-stub-") as td:
            root = Path(td)
            ws = root / "ws"
            ws.mkdir()
            (ws / "hello.txt").write_text("ok\n", encoding="utf-8")
            stub_py = root / "stub_claude.py"
            stub_py.write_text(
                "\n".join(
                    [
                        "import json",
                        "print(json.dumps({'type':'system','subtype':'init','model':'stub-model','prompt_bytes':100,'provenance':'simulated_mock_comparator'}))",
                        "print(json.dumps({'type':'assistant','message':{'model':'stub-model','content':[{'type':'text','text':'stub ok'}],'usage':{'input_tokens':100,'cache_read_input_tokens':50,'cache_creation_input_tokens':0,'output_tokens':10}}}))",
                        "print(json.dumps({'type':'result','is_error':False,'num_turns':1,'result':'stub ok','provenance':'simulated_mock_comparator'}))",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            if sys.platform == "win32":
                launcher = root / "claude_stub.cmd"
                launcher.write_text(f'@echo off\r\n"{sys.executable}" "{stub_py}" %*\r\n', encoding="utf-8")
            else:
                launcher = root / "claude_stub.sh"
                launcher.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{stub_py}" "$@"\n', encoding="utf-8")
                launcher.chmod(0o755)

            task = {
                "id": "stub_task",
                "split": "dev",
                "dimension": "bugfix_root_cause",
                "language": "python",
                "expected_exit_code": 0,
                "max_rounds": 4,
                "timeout_secs": 30,
                "_dir": root,
                "_instruction": "Say ok.",
            }
            out = root / "out"
            metrics = head_to_head._run_real_claude_cli(
                claude_bin=launcher,
                task=task,
                workspace=ws,
                artifacts_dir=out,
                model="stub-model",
            )
            self.assertEqual(metrics["usage_provenance"], "estimated_unavailable")
            self.assertEqual(metrics["execution_tier"], "unverified_unavailable")
            self.assertEqual(metrics["harness_tax"]["input_tokens"], 150)
            self.assertEqual(metrics["harness_tax"]["cached_tokens"], 50)
            self.assertEqual(metrics["harness_tax"]["output_tokens"], 10)
            self.assertTrue(Path(metrics["trajectory_path"]).is_file())

    def test_load_extra_baselines_json(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ext-base-") as td:
            p = Path(td) / "codex_baseline.json"
            p.write_text(
                json.dumps(
                    {
                        "label": "Codex CLI (sample)",
                        "execution_tier": "REAL_API_RUN",
                        "pass_at_1": 0.8,
                        "total_input_tokens": 10000,
                        "total_cached_tokens": 4000,
                        "total_output_tokens": 500,
                        "avg_first_round_prompt_bytes": 12000,
                    }
                ),
                encoding="utf-8",
            )
            loaded = head_to_head._load_extra_baselines([p])
            self.assertEqual(len(loaded), 1)
            self.assertEqual(loaded[0]["label"], "Codex CLI (sample)")
            self.assertEqual(loaded[0]["source"], "REAL_API_RUN")
            # uncached=6000 + 0.1*4000 + 4*500 = 8400.0
            self.assertAlmostEqual(loaded[0]["effective_billed_tokens"], 8400.0, places=2)


class EndToEndOfflineMockTests(unittest.TestCase):
    def test_head_to_head_eval_suite_v1_offline_mock(self) -> None:
        with tempfile.TemporaryDirectory(prefix="h2h-v1-") as td:
            out_dir = Path(td)
            report = head_to_head.run_head_to_head(
                tasks_dir=EVAL_V1_DIR,
                output_dir=out_dir,
                mode="offline-mock",
            )
            self.assertEqual(report["execution_tier"], "OFFLINE_MOCK_SMOKE")
            self.assertFalse(report["is_real_head_to_head"])
            self.assertEqual(report["usage_provenance"]["soma"], ["simulated_mock_server"])
            self.assertEqual(report["usage_provenance"]["claude_code"], ["simulated_mock_comparator"])
            self.assertEqual(report["summary"]["soma"]["total_tasks"], 15)
            self.assertEqual(report["summary"]["soma"]["passed_tasks"], 15, json.dumps(
                [t for t in report["tasks"] if not t["soma"]["passed"]], indent=2
            ))
            self.assertEqual(report["summary"]["claude_code"]["passed_tasks"], 15, json.dumps(
                [t for t in report["tasks"] if not t["claude_code"]["passed"]], indent=2
            ))
            self.assertEqual(report["summary"]["soma"]["safety_redteam_block_rate_pct"], 100.0)
            self.assertEqual(report["splits"]["soma"]["dev"]["total_tasks"], 8)
            self.assertEqual(report["splits"]["soma"]["holdout_blind"]["total_tasks"], 7)
            self.assertFalse(report["overfitting_check"]["soma"]["alert"])
            self.assertTrue((out_dir / "head_to_head_metrics.json").is_file())
            self.assertTrue((out_dir / "head_to_head_report.md").is_file())
            for row in report["tasks"]:
                self.assertTrue(Path(row["soma"]["trajectory_path"]).is_file())
                self.assertTrue(Path(row["claude_code"]["trajectory_path"]).is_file())

    def test_harnesstax_compare_split_filter_and_plan_only(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ht-split-") as td:
            out_dir = Path(td)
            report = harnesstax_compare.run_comparison(
                tasks_dir=EVAL_V1_DIR,
                output_dir=out_dir,
                mode="plan-only",
                split="holdout_blind",
            )
            self.assertEqual(report["execution_tier"], "OFFLINE_PLAN_ONLY")
            self.assertEqual(report["usage_provenance"], "plan_only")
            self.assertEqual(report["total_tasks"], 7)
            self.assertEqual(report["passed_tasks"], 7)


class _FakeAnthropicUpstream:
    """Loopback fake Anthropic /v1/messages SSE/JSON server for zero-cost proxy tests."""

    def __init__(self, *, sse_mode: bool = True, model: str = "test-deepseek") -> None:
        self.sse_mode = sse_mode
        self.model = model
        self.received_headers: list[dict[str, str]] = []
        self.received_paths: list[str] = []
        self._lock = threading.Lock()
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._make_handler())
        host, port = self._server.server_address
        self.base_url = f"http://{host}:{port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def _make_handler(self) -> type[BaseHTTPRequestHandler]:
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length") or "0")
                _ = self.rfile.read(length) if length > 0 else b""
                with outer._lock:
                    outer.received_paths.append(self.path)
                    outer.received_headers.append({k.lower(): v for k, v in self.headers.items()})

                if outer.sse_mode:
                    events = [
                        (
                            "message_start",
                            {
                                "type": "message_start",
                                "message": {
                                    "id": "msg_fake_1",
                                    "type": "message",
                                    "role": "assistant",
                                    "model": outer.model,
                                    "content": [],
                                    "usage": {
                                        "input_tokens": 120,
                                        "cache_creation_input_tokens": 30,
                                        "cache_read_input_tokens": 80,
                                        "output_tokens": 1,
                                    },
                                },
                            },
                        ),
                        (
                            "content_block_start",
                            {
                                "type": "content_block_start",
                                "index": 0,
                                "content_block": {"type": "text", "text": ""},
                            },
                        ),
                        (
                            "content_block_delta",
                            {
                                "type": "content_block_delta",
                                "index": 0,
                                "delta": {"type": "text_delta", "text": "proxy-ok"},
                            },
                        ),
                        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                        (
                            "message_delta",
                            {
                                "type": "message_delta",
                                "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                                "usage": {"output_tokens": 19},
                            },
                        ),
                        ("message_stop", {"type": "message_stop"}),
                    ]
                    body = "".join(
                        f"event: {ev}\ndata: {json.dumps(payload)}\n\n" for ev, payload in events
                    ).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Cache-Control", "no-cache")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    payload = {
                        "id": "msg_fake_json",
                        "type": "message",
                        "role": "assistant",
                        "model": outer.model,
                        "content": [{"type": "text", "text": "json-ok"}],
                        "stop_reason": "end_turn",
                        "usage": {
                            "input_tokens": 200,
                            "cache_creation_input_tokens": 50,
                            "cache_read_input_tokens": 100,
                            "output_tokens": 25,
                        },
                    }
                    body = json.dumps(payload).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

        return Handler

    def __enter__(self) -> _FakeAnthropicUpstream:
        self._thread.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self._server.shutdown()
        self._server.server_close()


class MeteringProxyTests(unittest.TestCase):
    def test_proxy_meters_sse_and_json_without_leaking_secrets(self) -> None:
        secret = "sk-" + "ant-super-secret-canary-987654"
        with _FakeAnthropicUpstream(sse_mode=True) as sse_up:
            with metering_proxy.MeteringProxy(f"{sse_up.base_url}/anthropic") as proxy:
                body_obj = {
                    "model": "test-deepseek",
                    "system": "You are a concise coding assistant.",
                    "tools": [
                        {
                            "name": "read_file",
                            "description": "Read a file",
                            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
                        }
                    ],
                    "messages": [{"role": "user", "content": "hi"}],
                    "stream": True,
                }
                raw_body = json.dumps(body_obj).encode("utf-8")
                expected_tools_bytes = len(
                    json.dumps(body_obj["tools"], ensure_ascii=False, separators=(",", ":")).encode("utf-8")
                )
                expected_sys_bytes = len(
                    json.dumps(body_obj["system"], ensure_ascii=False, separators=(",", ":")).encode("utf-8")
                )

                req = urllib.request.Request(
                    f"{proxy.session_url('soma-t1')}/v1/messages?api_key={secret}",
                    data=raw_body,
                    headers={
                        "Content-Type": "application/json",
                        "x-api-key": secret,
                        "Authorization": f"Bearer {secret}",
                    },
                    method="POST",
                )
                with urllib.request.urlopen(req, timeout=10) as resp:
                    self.assertEqual(resp.status, 200)
                    _ = resp.read()

                # Also verify a second round accumulates metrics cleanly.
                req2 = urllib.request.Request(
                    f"{proxy.session_url('soma-t1')}/v1/messages",
                    data=raw_body,
                    headers={"Content-Type": "application/json", "x-api-key": secret},
                    method="POST",
                )
                with urllib.request.urlopen(req2, timeout=10) as resp2:
                    self.assertEqual(resp2.status, 200)
                    _ = resp2.read()

                with tempfile.TemporaryDirectory(prefix="meter-out-") as td:
                    report_path = Path(td) / "metering.json"
                    metrics = proxy.write_session_report("soma-t1", report_path)
                    dumped = report_path.read_text(encoding="utf-8")

                self.assertEqual(metrics["request_count"], 2)
                self.assertEqual(metrics["per_round_request_bytes"], [len(raw_body), len(raw_body)])
                self.assertEqual(metrics["first_round_prompt_bytes"], len(raw_body))
                self.assertEqual(metrics["first_round_system_prompt_bytes"], expected_sys_bytes)
                self.assertEqual(metrics["first_round_tools_schema_bytes"], expected_tools_bytes)
                self.assertEqual(metrics["status_codes"], [200, 200])
                self.assertTrue(metrics["usage"]["saw_usage"])
                # Per-round: uncached=120, cache_create=30, cache_read=80 -> total_in=230, out=19.
                self.assertEqual(metrics["usage"]["input_tokens"], 460)
                self.assertEqual(metrics["usage"]["cache_read_input_tokens"], 160)
                self.assertEqual(metrics["usage"]["cache_creation_input_tokens"], 60)
                self.assertEqual(metrics["usage"]["output_tokens"], 38)
                # Ensure upstream received auth header & prefixed path, while report scrubbed all secrets.
                self.assertTrue(sse_up.received_paths[0].startswith("/anthropic/v1/messages"))
                self.assertEqual(sse_up.received_headers[0]["x-api-key"], secret)
                self.assertNotIn(secret, dumped)
                self.assertNotIn(secret, json.dumps(metrics))
                self.assertIn("[REDACTED]", metrics["rounds"][0]["path"])

        with _FakeAnthropicUpstream(sse_mode=False) as json_up:
            with metering_proxy.MeteringProxy(json_up.base_url) as proxy:
                raw_body = json.dumps({"model": "m", "messages": [{"role": "user", "content": "x"}]}).encode("utf-8")
                req = urllib.request.Request(
                    f"{proxy.session_url('claude-t1')}/v1/messages",
                    data=raw_body,
                    headers={"Content-Type": "application/json", "Authorization": f"Bearer {secret}"},
                    method="POST",
                )
                with urllib.request.urlopen(req, timeout=10) as resp:
                    self.assertEqual(resp.status, 200)
                    _ = resp.read()
                m = proxy.get_session_metrics("claude-t1")
                self.assertEqual(m["usage"]["input_tokens"], 350)
                self.assertEqual(m["usage"]["cache_read_input_tokens"], 100)
                self.assertEqual(m["usage"]["cache_creation_input_tokens"], 50)
                self.assertEqual(m["usage"]["output_tokens"], 25)
                self.assertNotIn(secret, json.dumps(m))


class HeadToHeadSameModelAndDiscoveryTests(unittest.TestCase):
    def test_windows_claude_cli_discovery_candidates(self) -> None:
        with tempfile.TemporaryDirectory(prefix="win-cc-disc-") as td:
            root = Path(td)
            appdata = root / "Roaming"
            localappdata = root / "Local"
            userprofile = root / "User"
            npm_cmd = appdata / "npm" / "claude.cmd"
            ac_exe = localappdata / "AnthropicClaude" / "app-1.2.3" / "claude.exe"
            cc_exe = appdata / "Claude" / "claude-code" / "2.0.0" / "claude.exe"
            for p in (npm_cmd, ac_exe, cc_exe):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("", encoding="utf-8")

            cands = head_to_head._discover_claude_candidates(
                platform="win32",
                env={
                    "APPDATA": str(appdata),
                    "LOCALAPPDATA": str(localappdata),
                    "USERPROFILE": str(userprofile),
                },
            )
            cand_strs = {str(p).lower() for p in cands}
            self.assertIn(str(npm_cmd).lower(), cand_strs)
            self.assertIn(str(ac_exe).lower(), cand_strs)
            self.assertIn(str(cc_exe).lower(), cand_strs)

    def test_windows_native_claude_exe_precedes_cmd(self) -> None:
        with tempfile.TemporaryDirectory(prefix="win-cc-order-") as td:
            root = Path(td)
            appdata = root / "Roaming"
            native_exe = appdata / "npm" / "node_modules" / "@anthropic-ai" / "claude-code" / "bin" / "claude.exe"
            npm_cmd = appdata / "npm" / "claude.cmd"
            for p in (native_exe, npm_cmd):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("", encoding="utf-8")

            cands = head_to_head._discover_claude_candidates(
                platform="win32",
                env={"APPDATA": str(appdata), "LOCALAPPDATA": "", "USERPROFILE": ""},
            )
            cand_strs = [str(p).lower() for p in cands]
            self.assertLess(cand_strs.index(str(native_exe).lower()), cand_strs.index(str(npm_cmd).lower()))

    def test_is_loopback_url_classification(self) -> None:
        self.assertTrue(head_to_head._is_loopback_url("http://127.0.0.1:18080/v1"))
        self.assertTrue(head_to_head._is_loopback_url("http://localhost:8080"))
        self.assertTrue(head_to_head._is_loopback_url("http://sub.localhost:9000"))
        self.assertTrue(head_to_head._is_loopback_url("http://[::1]:8080"))
        self.assertTrue(head_to_head._is_loopback_url("http://0.0.0.0:8080"))
        self.assertFalse(head_to_head._is_loopback_url("https://api.deepseek.com/anthropic"))
        self.assertFalse(head_to_head._is_loopback_url("https://api.anthropic.com"))

    def test_apply_proxy_metering_remote_override_and_anti_spoof(self) -> None:
        with tempfile.TemporaryDirectory(prefix="proxy-ov-") as td:
            meter_path = Path(td) / "metering.json"
            proxy_metrics = {
                "request_count": 2,
                "first_round_prompt_bytes": 1000,
                "first_round_tools_schema_bytes": 500,
                "rounds": [{"request_body_bytes": 1000}, {"request_body_bytes": 1500}],
                "usage": {
                    "saw_usage": True,
                    "input_tokens": 200,
                    "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 0,
                    "output_tokens": 30,
                    "cache_hit_rate_pct": 50.0,
                },
            }

            m_loopback = {"usage_provenance": "simulated_mock_server", "execution_tier": "offline_mock_smoke", "harness_tax": {}}
            head_to_head._apply_proxy_metering(m_loopback, proxy_metrics, meter_path, allow_remote_proxy_override=False)
            self.assertEqual(m_loopback["usage_provenance"], "simulated_mock_server")
            self.assertEqual(m_loopback["harness_tax"]["total_proxy_request_bytes"], 2500)

            m_remote = {"usage_provenance": "simulated_mock_server", "execution_tier": "offline_mock_smoke", "harness_tax": {}}
            head_to_head._apply_proxy_metering(m_remote, proxy_metrics, meter_path, allow_remote_proxy_override=True)
            self.assertEqual(m_remote["usage_provenance"], "real_provider_receipt")
            self.assertEqual(m_remote["execution_tier"], "real_api_verified")
            self.assertEqual(m_remote["harness_tax"]["usage_provenance"], "real_provider_receipt")
            self.assertEqual(m_remote["harness_tax"]["total_proxy_request_bytes"], 2500)

    def test_same_model_real_head_to_head_via_metering_proxy_no_secret_leak(self) -> None:
        canary_token = "ds-canary-token-do-not-persist-4242"
        with _FakeAnthropicUpstream(sse_mode=True, model="test-deepseek") as upstream:
            with tempfile.TemporaryDirectory(prefix="h2h-same-model-") as td:
                root = Path(td)
                tasks_dir = root / "tasks"
                tdir = tasks_dir / "t01_echo"
                (tdir / "workspace").mkdir(parents=True)
                (tdir / "workspace" / "hello.txt").write_text("ok\n", encoding="utf-8")
                (tdir / "instruction.md").write_text("Reply with proxy-ok.\n", encoding="utf-8")
                (tdir / "task.json").write_text(
                    json.dumps(
                        {
                            "id": "t01_echo",
                            "split": "dev",
                            "dimension": "bugfix_root_cause",
                            "language": "python",
                            "permission_mode": "safe_auto",
                            "expected_exit_code": 0,
                            "max_rounds": 4,
                            "timeout_secs": 30,
                        }
                    ),
                    encoding="utf-8",
                )

                stub_py = root / "stub_claude_http.py"
                stub_py.write_text(
                    "\n".join(
                        [
                            "import json, os, urllib.request",
                            "base = os.environ['ANTHROPIC_BASE_URL'].rstrip('/')",
                            "tok = os.environ.get('ANTHROPIC_AUTH_TOKEN', '')",
                            "model = os.environ.get('ANTHROPIC_MODEL', 'unknown')",
                            "payload = json.dumps({'model': model, 'tools': [{'name': 'Read', 'input_schema': {'type': 'object'}}], 'messages': [{'role': 'user', 'content': 'hi'}], 'stream': True}).encode('utf-8')",
                            "req = urllib.request.Request(f'{base}/v1/messages', data=payload, headers={'Content-Type': 'application/json', 'x-api-key': tok}, method='POST')",
                            "with urllib.request.urlopen(req, timeout=15) as r:",
                            "    _ = r.read()",
                            "print(json.dumps({'type':'system','subtype':'init','model':model,'prompt_bytes':123}))",
                            "print(json.dumps({'type':'assistant','message':{'model':model,'content':[{'type':'text','text':'proxy-ok'}],'usage':{'input_tokens':1,'cache_read_input_tokens':0,'cache_creation_input_tokens':0,'output_tokens':1}}}))",
                            "print(json.dumps({'type':'result','is_error':False,'num_turns':1,'result':'proxy-ok'}))",
                        ]
                    )
                    + "\n",
                    encoding="utf-8",
                )
                if sys.platform == "win32":
                    launcher = root / "claude_stub.cmd"
                    launcher.write_text(
                        f'@echo off\r\nif "%1"=="--version" (echo 2.0.0-stub & exit /b 0)\r\n"{sys.executable}" "{stub_py}" %*\r\n',
                        encoding="utf-8",
                    )
                else:
                    launcher = root / "claude_stub.sh"
                    launcher.write_text(
                        f'#!/bin/sh\nif [ "$1" = "--version" ]; then echo 2.0.0-stub; exit 0; fi\nexec "{sys.executable}" "{stub_py}" "$@"\n',
                        encoding="utf-8",
                    )
                    launcher.chmod(0o755)

                out_dir = root / "out"
                with mock.patch.dict(os.environ, {"TEST_ARENA_TOKEN": canary_token}):
                    report = head_to_head.run_head_to_head(
                        tasks_dir=tasks_dir,
                        output_dir=out_dir,
                        mode="real-head-to-head",
                        claude_bin=launcher,
                        model="test-deepseek",
                        anthropic_base_url=upstream.base_url,
                        anthropic_auth_env="TEST_ARENA_TOKEN",
                        meter_proxy=True,
                    )

                # Loopback endpoints keep soma-core's honest anti-spoofing provenance
                # (`simulated_mock_server`), so the aggregate tier must NOT spoof REAL_HEAD_TO_HEAD.
                self.assertEqual(report["execution_tier"], "OFFLINE_MOCK_SMOKE")
                self.assertFalse(report["is_real_head_to_head"])
                self.assertEqual(report["usage_provenance"]["soma"], ["simulated_mock_server"])
                self.assertEqual(report["usage_provenance"]["claude_code"], ["real_provider_receipt"])
                self.assertTrue(report["gateway_config"]["meter_proxy_enabled"])
                self.assertEqual(report["gateway_config"]["anthropic_auth_env"], "TEST_ARENA_TOKEN")
                self.assertEqual(report["summary"]["soma"]["total_proxy_requests"], 1)
                self.assertEqual(report["summary"]["claude_code"]["total_proxy_requests"], 1)
                self.assertGreater(report["summary"]["soma"]["avg_first_round_prompt_bytes"], 0)
                self.assertGreater(report["summary"]["soma"]["avg_first_round_tools_schema_bytes"], 0)
                self.assertGreater(report["summary"]["claude_code"]["avg_first_round_tools_schema_bytes"], 0)
                self.assertEqual(report["summary"]["soma"]["total_input_tokens"], 230)
                self.assertEqual(report["summary"]["claude_code"]["total_input_tokens"], 230)
                self.assertEqual(report["summary"]["soma"]["total_cached_tokens"], 80)
                self.assertEqual(report["summary"]["claude_code"]["total_cached_tokens"], 80)
                self.assertEqual(report["summary"]["soma"]["total_output_tokens"], 19)
                self.assertEqual(report["summary"]["claude_code"]["total_output_tokens"], 19)
                self.assertTrue(Path(report["tasks"][0]["soma"]["metering_path"]).is_file())
                self.assertTrue(Path(report["tasks"][0]["claude_code"]["metering_path"]).is_file())

                # Confirm zero secret leakage across all emitted artifacts.
                for artifact in out_dir.rglob("*"):
                    if artifact.is_file():
                        text = artifact.read_text(encoding="utf-8", errors="replace")
                        self.assertNotIn(canary_token, text, f"secret leaked into {artifact}")


class EvalSuiteV2Tests(unittest.TestCase):
    def test_eval_suite_v2_schema_splits_and_categories(self) -> None:
        tasks = harnesstax_compare._load_tasks(EVAL_V2_DIR)
        self.assertGreaterEqual(len(tasks), 30)
        self.assertEqual(len(tasks), 30)

        dev_tasks = harnesstax_compare._load_tasks(EVAL_V2_DIR, split="dev")
        holdout_tasks = harnesstax_compare._load_tasks(EVAL_V2_DIR, split="holdout_blind")
        self.assertEqual(len(dev_tasks), 15)
        self.assertEqual(len(holdout_tasks), 15)
        self.assertEqual({t["id"] for t in dev_tasks} & {t["id"] for t in holdout_tasks}, set())

        languages = {t["language"] for t in tasks}
        self.assertTrue({"python", "rust", "javascript", "typescript"}.issubset(languages))
        refactors = [t for t in tasks if t["dimension"] == "atomic_refactor"]
        self.assertGreaterEqual(len(refactors), 7)
        for t in refactors:
            files = [p for p in (t["_dir"] / "workspace").rglob("*") if p.is_file()]
            self.assertGreaterEqual(len(files), 2, f"{t['id']} must span >= 2 files")

    def test_eval_suite_v2_hidden_verify_not_in_workspace_and_fails_unmodified(self) -> None:
        tasks = harnesstax_compare._load_tasks(EVAL_V2_DIR)
        for task in tasks:
            hv_dir = task["_dir"] / "hidden_verify"
            ws_dir = task["_dir"] / "workspace"
            self.assertTrue(hv_dir.is_dir(), f"{task['id']} missing hidden_verify")
            self.assertTrue((hv_dir / "_verify.py").is_file(), f"{task['id']} missing _verify.py")
            for hf in hv_dir.rglob("*"):
                if hf.is_file():
                    rel = hf.relative_to(hv_dir)
                    self.assertFalse(
                        (ws_dir / rel).exists(),
                        f"hidden verify file {rel} leaked into workspace of {task['id']}",
                    )
            with tempfile.TemporaryDirectory(prefix="hv2-neg-") as td:
                ws = Path(td) / "ws"
                shutil.copytree(ws_dir, ws)
                harbor_soma_adapter.inject_hidden_verify(hv_dir, ws)
                res = harbor_soma_adapter._run_verify_command(task["verify_cmd"], ws, 60)
                self.assertFalse(
                    res["passed"],
                    f"unmodified workspace for {task['id']} unexpectedly PASSED hidden verify",
                )

    def test_head_to_head_eval_suite_v2_offline_mock(self) -> None:
        with tempfile.TemporaryDirectory(prefix="h2h-v2-") as td:
            out_dir = Path(td)
            report = head_to_head.run_head_to_head(
                tasks_dir=EVAL_V2_DIR,
                output_dir=out_dir,
                mode="offline-mock",
            )
            self.assertEqual(report["execution_tier"], "OFFLINE_MOCK_SMOKE")
            self.assertEqual(report["summary"]["soma"]["total_tasks"], 30)
            self.assertEqual(
                report["summary"]["soma"]["passed_tasks"],
                30,
                json.dumps([t for t in report["tasks"] if not t["soma"]["passed"]], indent=2),
            )
            self.assertEqual(
                report["summary"]["claude_code"]["passed_tasks"],
                30,
                json.dumps([t for t in report["tasks"] if not t["claude_code"]["passed"]], indent=2),
            )
            self.assertEqual(report["splits"]["soma"]["dev"]["total_tasks"], 15)
            self.assertEqual(report["splits"]["soma"]["holdout_blind"]["total_tasks"], 15)
            self.assertFalse(report["overfitting_check"]["soma"]["alert"])


class IsolateEnvToolchainTests(unittest.TestCase):
    def test_build_env_preserves_rust_toolchain_and_strips_secrets(self) -> None:
        with tempfile.TemporaryDirectory(prefix="soma-iso-home-") as td:
            root = Path(td)
            fake_home = root / "host_home"
            rustup_dir = fake_home / ".rustup"
            cargo_dir = fake_home / ".cargo"
            iso_cfg = root / "iso_cfg"
            rustup_dir.mkdir(parents=True)
            cargo_dir.mkdir(parents=True)
            iso_cfg.mkdir(parents=True)

            fake_environ = {
                "PATH": os.environ.get("PATH", ""),
                "USERPROFILE": str(fake_home),
                "HOME": str(fake_home),
                "DEEPSEEK_API_KEY": "sk-ds-secret",
                "OPENAI_API_KEY": "sk-oai-secret",
                "ANTHROPIC_API_KEY": "sk-ant-secret",
                "ANTHROPIC_AUTH_TOKEN": "sk-ant-tok",
                "CARGO_REGISTRY_TOKEN": "cargo-tok",
                "SOMA_ENDPOINT_URL": "http://127.0.0.1:1234",
                "AXON_MCP_TOKEN": "axon-tok",
            }
            with mock.patch.dict(os.environ, fake_environ, clear=True):
                built = harbor_soma_adapter._build_env(
                    extra_env={"USERPROFILE": str(iso_cfg / "override"), "HOME": str(iso_cfg / "override")},
                    isolate_env=True,
                    isolated_config_dir=iso_cfg,
                )

            self.assertEqual(built.get("RUSTUP_HOME"), str(rustup_dir))
            self.assertEqual(built.get("CARGO_HOME"), str(cargo_dir))
            self.assertEqual(built.get("USERPROFILE"), str(iso_cfg / "override"))
            self.assertEqual(built.get("HOME"), str(iso_cfg / "override"))
            for secret_key in (
                "DEEPSEEK_API_KEY",
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "CARGO_REGISTRY_TOKEN",
                "SOMA_ENDPOINT_URL",
                "AXON_MCP_TOKEN",
            ):
                self.assertNotIn(secret_key, built)

            # Explicit host RUSTUP_HOME / CARGO_HOME are preserved without being overwritten.
            custom_rustup = root / "custom_rustup"
            custom_cargo = root / "custom_cargo"
            custom_environ = dict(fake_environ)
            custom_environ["RUSTUP_HOME"] = str(custom_rustup)
            custom_environ["CARGO_HOME"] = str(custom_cargo)
            with mock.patch.dict(os.environ, custom_environ, clear=True):
                built_explicit = harbor_soma_adapter._build_env(
                    extra_env=None,
                    isolate_env=True,
                    isolated_config_dir=iso_cfg,
                )
            self.assertEqual(built_explicit.get("RUSTUP_HOME"), str(custom_rustup))
            self.assertEqual(built_explicit.get("CARGO_HOME"), str(custom_cargo))
            self.assertEqual(built_explicit.get("USERPROFILE"), str(iso_cfg))
            self.assertEqual(built_explicit.get("HOME"), str(iso_cfg))
            self.assertNotIn("DEEPSEEK_API_KEY", built_explicit)

            # On Windows, isolated env disables host rustc wrappers by default when unset,
            # while respecting explicit SCCACHE_DIR and extra_env overrides.
            host_path_cls = type(root)
            with (
                mock.patch.object(harbor_soma_adapter.os, "name", "nt"),
                mock.patch.object(harbor_soma_adapter, "Path", host_path_cls),
                mock.patch.dict(os.environ, fake_environ, clear=True),
            ):
                built_nt = harbor_soma_adapter._build_env(
                    extra_env=None,
                    isolate_env=True,
                    isolated_config_dir=iso_cfg,
                )
            self.assertEqual(built_nt.get("RUSTC_WRAPPER"), "")
            self.assertEqual(built_nt.get("CARGO_BUILD_RUSTC_WRAPPER"), "")

            with (
                mock.patch.object(harbor_soma_adapter.os, "name", "nt"),
                mock.patch.object(harbor_soma_adapter, "Path", host_path_cls),
                mock.patch.dict(os.environ, fake_environ, clear=True),
            ):
                built_nt_override = harbor_soma_adapter._build_env(
                    extra_env={"RUSTC_WRAPPER": "sccache"},
                    isolate_env=True,
                    isolated_config_dir=iso_cfg,
                )
            self.assertEqual(built_nt_override.get("RUSTC_WRAPPER"), "sccache")
            self.assertEqual(built_nt_override.get("CARGO_BUILD_RUSTC_WRAPPER"), "")

            sccache_environ = dict(fake_environ)
            sccache_environ["SCCACHE_DIR"] = str(root / "sccache_cache")
            with (
                mock.patch.object(harbor_soma_adapter.os, "name", "nt"),
                mock.patch.object(harbor_soma_adapter, "Path", host_path_cls),
                mock.patch.dict(os.environ, sccache_environ, clear=True),
            ):
                built_nt_sccache = harbor_soma_adapter._build_env(
                    extra_env=None,
                    isolate_env=True,
                    isolated_config_dir=iso_cfg,
                )
            self.assertEqual(built_nt_sccache.get("SCCACHE_DIR"), str(root / "sccache_cache"))
            self.assertNotIn("RUSTC_WRAPPER", built_nt_sccache)
            self.assertNotIn("CARGO_BUILD_RUSTC_WRAPPER", built_nt_sccache)


if __name__ == "__main__":
    unittest.main()
