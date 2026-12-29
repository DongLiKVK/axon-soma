#!/usr/bin/env python3
"""Unit tests for scripts/reclaim_local_targets.py."""

from __future__ import annotations

import importlib.util
import json
import os
import stat
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock


def _load_module():
    mod_path = Path(__file__).resolve().parent / "reclaim_local_targets.py"
    spec = importlib.util.spec_from_file_location("reclaim_local_targets", mod_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Failed to load {mod_path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


reclaim = _load_module()


def _make_cargo_target(
    run_dir: Path,
    name: str,
    *,
    payload_bytes: int = 4096,
    age_minutes: float = 0.0,
    with_signature: bool = True,
) -> Path:
    tdir = run_dir / name
    deps = tdir / "debug" / "deps"
    deps.mkdir(parents=True, exist_ok=True)
    if with_signature:
        tag = tdir / "CACHEDIR.TAG"
        tag.write_bytes(reclaim.CACHEDIR_SIG + b"\n")
    blob = deps / "artifact.rlib"
    blob.write_bytes(b"X" * payload_bytes)
    ts = time.time() - age_minutes * 60.0
    for root, dirs, files in os.walk(tdir, topdown=False):
        base = Path(root)
        for fn in files:
            os.utime(base / fn, (ts, ts))
        for dn in dirs:
            os.utime(base / dn, (ts, ts))
    os.utime(tdir, (ts, ts))
    return tdir


class ReclaimLocalTargetsTests(unittest.TestCase):
    def test_dry_run_preserves_everything_and_skips_non_cargo_entries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs = Path(tmp) / "runs"
            run = runs / "soma24-test"
            old_t = _make_cargo_target(run, "cargo-target-R01", age_minutes=30)
            notes = run / "cargo-target-notes"
            notes.mkdir(parents=True)
            note_file = notes / "readme.txt"
            note_file.write_text("keep me", encoding="utf-8")
            snap = run / "eight-clean" / "src"
            snap.mkdir(parents=True)
            (snap / "lib.rs").write_text("fn main() {}", encoding="utf-8")
            log_file = run / "R01.log"
            log_file.write_text("test 0 ok\n", encoding="utf-8")

            rc, payload = reclaim.run_reclaim(
                runs_root=runs,
                apply=False,
                min_age_minutes=10.0,
                max_total_gb=20.0,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                process_lister=lambda: (True, ["pwsh.exe"], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
            )
            self.assertEqual(rc, 0)
            self.assertEqual(payload["deleted_count"], 0)
            self.assertEqual(
                [c["path"] for c in payload["candidates"]],
                ["soma24-test/cargo-target-R01"],
            )
            self.assertTrue(old_t.exists())
            self.assertTrue(note_file.exists())
            self.assertTrue(snap.exists())
            self.assertTrue(log_file.exists())

    def test_boundary_exact_process_matching_protects_only_matching_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs = Path(tmp) / "runs"
            run = runs / "soma24-test"
            bare = _make_cargo_target(run, "cargo-target", age_minutes=60)
            r12 = _make_cargo_target(run, "cargo-target-R12", age_minutes=60)
            r1 = _make_cargo_target(run, "cargo-target-R1", age_minutes=60)
            waiting = _make_cargo_target(
                run, "cargo-target-twelve-validation", age_minutes=60
            )

            proc_texts = [
                "pwsh.exe\n$env:CARGO_TARGET_DIR=Join-Path $dir 'cargo-target-R12'",
                'pwsh.exe\nif (Test-Path "$run/cargo-target-twelve-validation"){throw}',
            ]
            rc, payload = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=20.0,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=runs / "_reclaim_history.jsonl",
                process_lister=lambda: (True, proc_texts, ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
            )
            self.assertEqual(rc, 0)
            self.assertFalse(bare.exists())
            self.assertFalse(r1.exists())
            self.assertTrue(r12.exists())
            self.assertTrue(waiting.exists())
            self.assertEqual(
                payload["kept_active"],
                [
                    "soma24-test/cargo-target-R12",
                    "soma24-test/cargo-target-twelve-validation",
                ],
            )
            log_lines = (
                (runs / "_reclaim_history.jsonl").read_text(encoding="utf-8").splitlines()
            )
            self.assertEqual(len(log_lines), 1)
            entry = json.loads(log_lines[0])
            self.assertIn("soma24-test/cargo-target", entry["deleted"])
            self.assertIn("soma24-test/cargo-target-R1", entry["deleted"])

    def test_bare_name_match_does_not_protect_prefixed_sibling(self) -> None:
        texts = ["cargo.exe\n--target-dir D:\\x\\cargo-target\\debug"]
        self.assertEqual(reclaim.find_matching_process_count("cargo-target", texts), 1)
        self.assertEqual(
            reclaim.find_matching_process_count("cargo-target-R12", texts), 0
        )

    def test_process_scan_failure_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs = Path(tmp) / "runs"
            run = runs / "soma24-test"
            old_t = _make_cargo_target(run, "cargo-target-R02", age_minutes=120)

            rc, payload = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=20.0,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                process_lister=lambda: (False, [], "boom"),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
            )
            self.assertEqual(rc, 3)
            self.assertTrue(old_t.exists())
            self.assertEqual(payload["reclaimed_bytes"], 0)
            self.assertTrue(payload["errors"])

    def test_pressure_lru_evicts_oldest_under_cap_or_low_disk(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs = Path(tmp) / "runs"
            run = runs / "soma24-test"
            older = _make_cargo_target(
                run, "cargo-target-R10", payload_bytes=20000, age_minutes=6.0
            )
            newer = _make_cargo_target(
                run, "cargo-target-R11", payload_bytes=20000, age_minutes=3.0
            )
            brand_new = _make_cargo_target(
                run, "cargo-target-R12", payload_bytes=20000, age_minutes=0.5
            )
            now = time.time()
            cap_gb = 45000 / reclaim.GIB

            rc, payload = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=cap_gb,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                process_lister=lambda: (True, [], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
                now_fn=lambda: now,
            )
            self.assertEqual(rc, 0)
            self.assertFalse(older.exists())
            self.assertTrue(newer.exists())
            self.assertTrue(brand_new.exists())
            self.assertEqual(payload["deleted"], ["soma24-test/cargo-target-R10"])

            # Low-disk floor should evict `newer` (3m >= 2m) but spare `brand_new` (0.5m < 2m).
            rc2, payload2 = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=100.0,
                min_free_gb=100.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                process_lister=lambda: (True, [], ""),
                disk_free_fn=lambda _: 50 * reclaim.GIB,
                now_fn=lambda: now,
            )
            self.assertEqual(rc2, 0)
            self.assertFalse(newer.exists())
            self.assertTrue(brand_new.exists())
            self.assertEqual(payload2["deleted"], ["soma24-test/cargo-target-R11"])

    def test_symlink_outside_runs_root_is_never_deleted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            runs = base / "runs"
            run = runs / "soma24-test"
            run.mkdir(parents=True)
            outside = base / "outside"
            marker = outside / "debug" / "deps" / "keep.rlib"
            marker.parent.mkdir(parents=True)
            marker.write_bytes(b"keep")
            (outside / "CACHEDIR.TAG").write_bytes(reclaim.CACHEDIR_SIG + b"\n")
            link = run / "cargo-target-escape"
            try:
                os.symlink(outside, link, target_is_directory=True)
            except (OSError, NotImplementedError) as exc:
                self.skipTest(f"symlink unavailable: {exc}")

            rc, payload = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=0.0,
                max_total_gb=0.0,
                min_free_gb=0.0,
                pressure_min_age_minutes=0.0,
                force=False,
                log_file=None,
                process_lister=lambda: (True, [], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
            )
            self.assertEqual(rc, 0)
            self.assertTrue(marker.exists())
            self.assertTrue(link.is_symlink())
            self.assertEqual(payload["deleted"], [])

    def test_readonly_file_and_pythonw_none_stdout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs = Path(tmp) / "runs"
            run = runs / "soma24-test"
            ro_dir = _make_cargo_target(run, "cargo-target-ro", age_minutes=30)
            ro_file = ro_dir / "debug" / "deps" / "artifact.rlib"
            os.chmod(ro_file, stat.S_IREAD)

            with mock.patch.object(sys, "stdout", None):
                rc, payload = reclaim.run_reclaim(
                    runs_root=runs,
                    apply=True,
                    min_age_minutes=10.0,
                    max_total_gb=20.0,
                    min_free_gb=0.0,
                    pressure_min_age_minutes=2.0,
                    force=False,
                    log_file=None,
                    process_lister=lambda: (True, [], ""),
                    disk_free_fn=lambda _: 500 * reclaim.GIB,
                )
                reclaim._print_human(payload)
            self.assertEqual(rc, 0)
            self.assertFalse(ro_dir.exists())

    def test_busy_lock_skips_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs = Path(tmp) / "runs"
            run = runs / "soma24-test"
            old_t = _make_cargo_target(run, "cargo-target-R05", age_minutes=60)
            held = reclaim.acquire_lock(runs / ".reclaim.lock")
            self.assertIsNotNone(held)
            try:
                rc, payload = reclaim.run_reclaim(
                    runs_root=runs,
                    apply=True,
                    min_age_minutes=10.0,
                    max_total_gb=20.0,
                    min_free_gb=0.0,
                    pressure_min_age_minutes=2.0,
                    force=False,
                    log_file=None,
                    process_lister=lambda: (True, [], ""),
                    disk_free_fn=lambda _: 500 * reclaim.GIB,
                )
            finally:
                reclaim.release_lock(held)
            self.assertEqual(rc, 0)
            self.assertTrue(payload.get("skipped_busy_lock"))
            self.assertTrue(old_t.exists())

    def test_alert_breaker_writes_cools_down_and_clears(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs = Path(tmp) / "runs"
            run = runs / "soma24-test"
            alert_file = runs / ".disk_pressure_alert.json"
            active_t = _make_cargo_target(
                run, "cargo-target-R99", payload_bytes=30000, age_minutes=30.0
            )
            calls: list[tuple[str, str]] = []

            def fake_notifier(title: str, body: str) -> tuple[bool, str]:
                calls.append((title, body))
                return True, "sent"

            t0 = time.time()
            cap_gb = 10000 / reclaim.GIB
            # Tick 1: active dir prevents reclaiming under cap -> alert active + toast sent.
            rc1, p1 = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=cap_gb,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                alert_file=alert_file,
                alert_cooldown_minutes=60.0,
                process_lister=lambda: (True, ["pwsh.exe cargo-target-R99"], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
                notifier=fake_notifier,
                now_fn=lambda: t0,
            )
            self.assertEqual(rc1, 0)
            self.assertTrue(active_t.exists())
            self.assertTrue(p1["alert"]["active"])
            self.assertEqual(p1["alert"]["reasons"], ["runs_cap_exceeded"])
            self.assertTrue(p1["alert"]["notified"])
            self.assertEqual(len(calls), 1)
            self.assertTrue(alert_file.is_file())

            # Tick 2 (10 min later): still breached, inside cooldown -> no second toast.
            rc2, p2 = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=cap_gb,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                alert_file=alert_file,
                alert_cooldown_minutes=60.0,
                process_lister=lambda: (True, ["pwsh.exe cargo-target-R99"], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
                notifier=fake_notifier,
                now_fn=lambda: t0 + 600,
            )
            self.assertEqual(rc2, 0)
            self.assertTrue(p2["alert"]["active"])
            self.assertFalse(p2["alert"]["notified"])
            self.assertEqual(p2["alert"]["notify_status"], "cooldown")
            self.assertEqual(len(calls), 1)

            # Tick 3 (61 min later): still breached, past cooldown -> toast fires again.
            _, p3 = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=cap_gb,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                alert_file=alert_file,
                alert_cooldown_minutes=60.0,
                process_lister=lambda: (True, ["pwsh.exe cargo-target-R99"], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
                notifier=fake_notifier,
                now_fn=lambda: t0 + 3660,
            )
            self.assertTrue(p3["alert"]["notified"])
            self.assertEqual(len(calls), 2)

            # Tick 4: process finishes -> dir deleted -> alert file automatically cleared.
            _, p4 = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=cap_gb,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                alert_file=alert_file,
                alert_cooldown_minutes=60.0,
                process_lister=lambda: (True, [], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
                notifier=fake_notifier,
                now_fn=lambda: t0 + 4000,
            )
            self.assertFalse(active_t.exists())
            self.assertFalse(p4["alert"]["active"])
            self.assertTrue(p4["alert"]["cleared"])
            self.assertFalse(alert_file.exists())

    def test_repo_target_reclaims_only_over_cap_and_preserves_root_markers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            runs = base / "runs"
            runs.mkdir()
            repo = base / "axon-soma"
            rt = _make_cargo_target(
                repo, "target", payload_bytes=20000, age_minutes=120.0
            )
            rel_dir = rt / "release"
            rel_dir.mkdir()
            (rel_dir / "app.exe").write_bytes(b"R" * 10000)
            tmp_sub = rt / "tmp"
            tmp_sub.mkdir()
            (tmp_sub / "scratch.bin").write_bytes(b"T" * 1000)
            old_ts = time.time() - 120 * 60.0
            for root, dirs, files in os.walk(rt, topdown=False):
                rp = Path(root)
                for fn in files:
                    os.utime(rp / fn, (old_ts, old_ts))
                for dn in dirs:
                    os.utime(rp / dn, (old_ts, old_ts))
            os.utime(rt, (old_ts, old_ts))
            tag = rt / "CACHEDIR.TAG"

            # Under cap: untouched.
            rc0, p0 = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=20.0,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                repo_target_dir=rt,
                max_repo_target_gb=1.0,
                repo_target_min_age_minutes=60.0,
                process_lister=lambda: (True, [], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
            )
            self.assertEqual(rc0, 0)
            self.assertEqual(p0["repo_target_deleted"], [])
            self.assertTrue((rt / "debug").exists())
            self.assertTrue(tmp_sub.exists())

            # Active process referencing axon-soma\target: protected even over cap!
            cap_gb = 15000 / reclaim.GIB
            _, p_act = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=20.0,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                repo_target_dir=rt,
                max_repo_target_gb=cap_gb,
                repo_target_min_age_minutes=60.0,
                process_lister=lambda: (
                    True,
                    [r"C:\x\axon-soma\target\debug\soma-desktop.exe"],
                    "",
                ),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
                notifier=lambda _t, _b: (True, "sent"),
            )
            self.assertEqual(p_act["repo_target_deleted"], [])
            self.assertTrue((rt / "debug").exists())
            self.assertIn("repo_target_cap_exceeded", p_act["alert"]["reasons"])

            # Idle over cap: deletes tmp/ then oldest subdir (debug or release), keeps CACHEDIR.TAG!
            _, p_ok = reclaim.run_reclaim(
                runs_root=runs,
                apply=True,
                min_age_minutes=10.0,
                max_total_gb=20.0,
                min_free_gb=0.0,
                pressure_min_age_minutes=2.0,
                force=False,
                log_file=None,
                repo_target_dir=rt,
                max_repo_target_gb=cap_gb,
                repo_target_min_age_minutes=60.0,
                process_lister=lambda: (True, [], ""),
                disk_free_fn=lambda _: 500 * reclaim.GIB,
                notifier=lambda _t, _b: (True, "sent"),
            )
            self.assertIn("target/tmp", p_ok["repo_target_deleted"])
            self.assertFalse(tmp_sub.exists())
            self.assertTrue(tag.exists())
            self.assertLessEqual(p_ok["repo_target_after_bytes"], int(cap_gb * reclaim.GIB))
            self.assertFalse(p_ok["alert"]["active"])


if __name__ == "__main__":
    unittest.main()
