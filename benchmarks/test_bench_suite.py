#!/usr/bin/env python3
"""Unit and offline integration test suite for Axon Soma benchmarks.

Pure Python 3 standard library (`unittest`). Run with:
    python -I -B -X utf8 -m unittest discover -s benchmarks -p "test_*.py" -v
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import harbor_soma_adapter  # noqa: E402
import harnesstax_compare  # noqa: E402
import head_to_head  # noqa: E402

SMOKE_DIR = BENCH_DIR / "smoke_tasks"
EVAL_V1_DIR = BENCH_DIR / "eval_suite_v1"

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


if __name__ == "__main__":
    unittest.main()
